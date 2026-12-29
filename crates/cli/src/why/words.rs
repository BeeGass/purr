//! A report in plain words: what a job waits for, when it may start and what would help.

use std::fmt::Write as _;

use purr_core::cluster::PartitionConfig;
use purr_core::ids::JobId;
use purr_core::job::{Job, JobState, Reason};
use purr_core::sched::{Change, Explanation};
use purr_core::spec::{JobKind, MemReq, Per};
use purr_core::time::{Span, Time};

use super::{Missing, Report, SOON, World};
use crate::facts::{self, Row};
use crate::text;

impl World<'_> {
    /// `job 12 (train, alice)`, or only the number of one nobody knows about.
    fn named(&self, id: JobId) -> String {
        self.job(id).map_or_else(
            || format!("job {id}"),
            |j| {
                let user = self.facts.user(j.spec.cred.uid);
                format!("job {id} ({}, {user})", j.spec.name)
            },
        )
    }

    /// `job 1 (a, x) and job 2 (b, y)`, at most three of them by name.
    fn several(&self, ids: &[JobId]) -> String {
        let mut names: Vec<String> = ids.iter().take(3).map(|id| self.named(*id)).collect();
        if ids.len() > 3 {
            names.push(format!("{} more", ids.len() - 3));
        }
        match names.pop() {
            Some(last) if names.is_empty() => last,
            Some(last) => format!("{} and {last}", names.join(", ")),
            None => String::new(),
        }
    }

    /// `2026-12-26T14:32:00 (in 00:25:00)`.
    fn when(&self, at: Time) -> String {
        let away = text::long_duration((at - self.facts.view.now).secs());
        format!("{} (in {away})", text::timestamp(at))
    }

    /// True if too little is left of its reservation for a job to start in it: the controller
    /// wants a minute, or the time limit if that is less. A reservation of no more than that
    /// is used until its end.
    fn too_late(&self, job: &Job) -> bool {
        let now = self.facts.view.now;
        let name = job.spec.res.reservation.as_ref();
        let mut all = self.cluster.reservations.iter();
        let found = all.find(|r| Some(&r.name) == name);
        let next = found.and_then(|r| r.period.next(now));
        let least = job
            .spec
            .res
            .time_min()
            .unwrap_or_else(|| job.limit.min(Span::from_mins(1)));
        next.is_some_and(|(from, until)| from <= now && until - from > least && until - now < least)
    }

    /// What to say after a time limit that the end of a reservation has cut.
    fn cut(job: &Job) -> String {
        if let (Some(asked), Some(minimum)) = (job.uncut, job.spec.res.time_min()) {
            return format!(
                ", shortened from {} with --time-min {}",
                text::long_limit(asked),
                text::long_limit(minimum)
            );
        }
        let (Some(asked), Some(name)) = (job.uncut, &job.spec.res.reservation) else {
            return String::new();
        };
        let asked = text::long_limit(asked);
        format!(", cut from {asked} because reservation {name} ends")
    }

    /// One line about a job that does not wait.
    pub(super) fn over(&self, job: &Job) -> String {
        let facts = &self.facts;
        let ended = job
            .end
            .map_or_else(String::new, |t| format!(" at {}", text::timestamp(t)));
        let since = |t: Option<Time>| t.map_or_else(String::new, text::timestamp);
        if job.ending.is_some() {
            return "is ending: its processes are being cleaned up".to_owned();
        }
        match job.state {
            JobState::Running => {
                let guest = job.alloc.as_ref().is_some_and(|a| a.guest);
                let guest = if guest { ", as a guest" } else { "" };
                let mut until = facts.end(job).map_or_else(
                    || "it has no time limit".to_owned(),
                    |t| format!("it may run until {}", text::timestamp(t)),
                );
                if job.uncut.is_some() {
                    let limit = text::long_limit(job.limit);
                    let _ = write!(until, " (a time limit of {limit}{})", Self::cut(job));
                }
                let nodes = facts.node_list(job);
                format!(
                    "has been running on {nodes} since {}{guest}; {until}",
                    since(job.start)
                )
            }
            JobState::Suspended => format!("has been suspended since {}", since(job.suspended)),
            JobState::Completed => {
                let ran = text::long_duration(job.elapsed(facts.view.now).secs());
                format!("completed{ended} after running for {ran}")
            }
            JobState::Failed if job.exit.signal != 0 => {
                format!("failed{ended}: killed by signal {}", job.exit.signal)
            }
            JobState::Failed => format!("failed{ended} with exit code {}", job.exit.code),
            JobState::Cancelled => {
                let by = job.cancelled_by.map(|uid| facts.user(uid));
                let by = by.map_or_else(String::new, |u| format!(" by {u}"));
                let before = if job.start.is_none() {
                    " before it started"
                } else {
                    ""
                };
                format!("was cancelled{by}{ended}{before}")
            }
            JobState::Deadline => {
                let limit = text::long_limit(job.spec.res.time_min().unwrap_or(job.limit));
                format!("missed its latest start{ended}. It needed {limit} before its deadline")
            }
            JobState::Timeout if job.reason == Reason::InactiveLimit => {
                format!("was ended{ended}: it left its GPUs unused for too long")
            }
            JobState::Timeout => {
                let limit = text::long_limit(job.limit);
                let cut = Self::cut(job);
                format!("was ended{ended}: it reached its time limit of {limit}{cut}")
            }
            JobState::OutOfMemory => {
                format!("was ended{ended}: it used more memory than it had")
            }
            JobState::NodeFail => format!("ended{ended} because its node failed"),
            JobState::Preempted => {
                format!("was preempted{ended}: it ran as a guest and had to leave")
            }
            state => format!("ended{ended} with state {}", state.name()),
        }
    }

    /// What to do about the way a job ended, in options that every command has which starts
    /// one.
    pub(super) fn advice(&self, job: &Job) -> Option<String> {
        let config = self.facts.config?;
        match job.state {
            JobState::Deadline => {
                Some("Choose a later --deadline or request a shorter --time.".to_owned())
            }
            // A longer limit is no cure for these.
            JobState::Timeout if job.reason == Reason::InactiveLimit || job.uncut.is_some() => None,
            JobState::Timeout => {
                let of = |p: &&PartitionConfig| {
                    let mut asked = job.parts.iter().map(|part| self.partition(*part));
                    asked.any(|name| name == p.name)
                };
                let most = config.partitions.iter().filter(of).map(|p| p.max_time);
                let double = job.limit.0.saturating_mul(2);
                let next = most.max()?.min(Span(double).max(Span::from_mins(1)));
                Some(if next > job.limit {
                    let next = text::typed_duration(next);
                    format!("Give it more time, such as --time {next}.")
                } else {
                    "Its partition does not allow a longer time limit.".to_owned()
                })
            }
            JobState::OutOfMemory => {
                let held = job.alloc.iter().flat_map(|a| &a.nodes).map(|n| n.mem_mb);
                let largest = config.nodes.iter().map(|n| n.mem_mb).max()?;
                let (option, had, each, most) = match job.spec.res.mem {
                    Some(MemReq::PerCpu(m)) => ("--mem-per-cpu", m, " for each CPU", u64::MAX),
                    Some(MemReq::PerGpu(m)) => ("--mem-per-gpu", m, " for each GPU", u64::MAX),
                    None | Some(MemReq::PerNode(_) | MemReq::WholeNode) => {
                        ("--mem", held.max()?, "", largest)
                    }
                };
                let next = had.saturating_mul(2).min(most);
                let (size, more) = (text::mem(had), text::mem(next));
                Some(if next > had {
                    format!("It had {size}{each}. Give it more, such as {option} {more}.")
                } else {
                    format!("It had {size}, and no node has more.")
                })
            }
            JobState::Failed if job.spec.kind == JobKind::Batch => {
                let row = Row { job, folded: None };
                let id = self.facts.id_text(&row, 0);
                Some(format!("What it printed: purr logs {id}"))
            }
            JobState::Pending
            | JobState::Running
            | JobState::Suspended
            | JobState::Completed
            | JobState::Cancelled
            | JobState::Failed
            | JobState::NodeFail
            | JobState::Preempted
            | JobState::BootFail => None,
        }
    }

    /// `at most 12G of memory per node (it asks for 32G)`.
    pub(super) fn change(&self, job: &Job, change: Change) -> Option<String> {
        let res = &job.spec.res;
        let asked = self.facts.asked(job);
        let size = |mb: u64| {
            if mb.is_multiple_of(1024) && mb > 0 {
                format!("{}G", mb / 1024)
            } else {
                format!("{mb}M")
            }
        };
        let memory = |m: MemReq| match m {
            MemReq::PerNode(m) => Some(format!("{} of memory per node", size(m))),
            MemReq::PerCpu(m) => Some(format!("{} of memory per CPU", size(m))),
            MemReq::PerGpu(m) => Some(format!("{} of memory per GPU", size(m))),
            MemReq::WholeNode => None,
        };
        Some(match change {
            Change::Limit(limit) => {
                // Limits are given in minutes, so only whole ones help.
                let minutes = limit.secs() / 60;
                if minutes == 0 {
                    return None;
                }
                format!(
                    "a time limit of at most {} (it asks for {})",
                    text::long_duration(minutes * 60),
                    text::long_limit(job.limit)
                )
            }
            Change::Memory(m) => {
                let now = match (res.mem, asked.mem) {
                    (Some(MemReq::WholeNode), _) => "it asks for all of a node's".to_owned(),
                    (Some(MemReq::PerNode(m) | MemReq::PerCpu(m) | MemReq::PerGpu(m)), _) => {
                        format!("it asks for {}", size(m))
                    }
                    (None, Some(MemReq::PerNode(m) | MemReq::PerCpu(m) | MemReq::PerGpu(m))) => {
                        format!("by default it gets {}", size(m))
                    }
                    (None, _) => "by default it gets all of a node's".to_owned(),
                };
                format!("at most {} ({now})", memory(m)?)
            }
            Change::CpusPerTask(n) => format!(
                "at most {n} CPUs for each task (it asks for {})",
                asked.cpus_per_task
            ),
            Change::Tasks(n) => format!("at most {n} tasks (it asks for {})", asked.tasks),
            Change::Nodes(n) => format!("at most {n} nodes (it asks for {})", asked.nodes),
            Change::Gres(at, n) => {
                let g = res.gres.get(usize::from(at))?;
                let kind = g
                    .model
                    .as_ref()
                    .map_or_else(|| g.kind.clone(), |m| format!("{}:{m}", g.kind));
                let per = match g.per {
                    Per::Node => "node",
                    Per::Task => "task",
                    Per::Job => "job",
                };
                format!("at most {n} {kind} per {per} (it asks for {})", g.count)
            }
            Change::Shared => "a node shared with other jobs (it asks for a whole one)".to_owned(),
        })
    }

    /// The reason a job cannot start whatever jobs end.
    fn blocked(&self, job: &Job, e: &Explanation, why: Reason) -> String {
        let missing = |m: &Missing<'_>| {
            let nodes = text::node_list(&m.nodes);
            if m.reason.is_empty() {
                format!("{nodes} ({})", m.state)
            } else {
                format!("{nodes} ({}: {})", m.state, m.reason)
            }
        };
        let gone: Vec<String> = self.missing(e).iter().map(missing).collect();
        let part = self.partition(e.part);
        let config = self.facts.config;
        let partition = config.and_then(|c| c.partitions.iter().find(|p| p.name == part));
        match why {
            Reason::Limit(_) if e.limit.is_some() => e
                .limit
                .as_ref()
                .map_or_else(String::new, |b| self.limit(job, b)),
            Reason::AccountNotAllowed => {
                let account = job.spec.account.as_deref().unwrap_or("none");
                format!("partition {part} does not take jobs of account {account}")
            }
            Reason::QosNotAllowed => {
                let qos = facts::qos(job);
                format!("partition {part} does not take jobs of QOS {qos}")
            }
            Reason::InvalidAccount => {
                "the account or association it was submitted with is no longer there".to_owned()
            }
            Reason::InvalidQos => {
                let qos = facts::qos(job);
                format!("there is no QOS {qos} any more")
            }
            Reason::QosUsageThreshold => {
                let qos = facts::qos(job);
                format!("its account has used more than the fair share that QOS {qos} asks for")
            }
            Reason::PartitionDown => format!("partition {part} is down, so nothing starts there"),
            Reason::PartitionInactive => format!("partition {part} is inactive"),
            Reason::PartitionTimeLimit => {
                let most = partition.map_or_else(String::new, |p| {
                    format!(" of {}", text::long_limit(p.max_time))
                });
                let asks = text::long_limit(job.limit);
                format!("its time limit of {asks} is above the maximum{most} of partition {part}")
            }
            Reason::PartitionNodeLimit => {
                format!("partition {part} does not allow as many nodes as it asks for, or as few")
            }
            Reason::ReqNodeNotAvail if gone.is_empty() => {
                "nodes that it needs are out of service".to_owned()
            }
            Reason::ReqNodeNotAvail => {
                format!(
                    "nodes that it needs are out of service: {}",
                    gone.join(", ")
                )
            }
            Reason::JobArrayTaskLimit => match self.facts.throttle(job) {
                Some(most) => format!("its array already runs {most} tasks, as many as it may"),
                None => "its array already runs as many tasks as it may".to_owned(),
            },
            Reason::MaxMemPerLimit => {
                format!("it asks for more memory than partition {part} allows")
            }
            why => format!("the controller reports {}", why.name()),
        }
    }

    /// Which of the licences that a job asks for are not there.
    fn short_of_licenses(job: &Job, e: &Explanation) -> Option<String> {
        let each = e.licenses.iter().map(|s| {
            let (name, wanted, free, total) = (&s.name, s.wanted, s.free, s.total);
            format!("{wanted} of license {name} ({free} of {total} free now)")
        });
        let each: Vec<String> = each.collect();
        let any = job.spec.res.licenses().is_some_and(|l| l.contains('|'));
        let which = if any && each.len() > 1 {
            format!("any one of {}", each.join(", "))
        } else {
            each.join(" and ")
        };
        (!each.is_empty()).then(|| format!("It waits for licenses: {which}."))
    }

    /// The lines about one partition.
    fn outlook(&self, job: &Job, e: &Explanation) -> Vec<String> {
        let changes = e.changes.iter().filter_map(|c| self.change(job, *c));
        let mut changes: Vec<String> = changes.map(|c| format!("  - {c}")).collect();
        if !changes.is_empty() {
            changes.insert(0, "Any one of these would let it start now:".to_owned());
        }
        if let Some(why) = e.blocked {
            let why = self.blocked(job, e, why);
            changes.insert(0, format!("It cannot start: {why}."));
            return changes;
        }
        let part = self.partition(e.part);
        let mut lines = Vec::new();
        if e.guest {
            lines.push(format!(
                "Jobs of partition {part} run on what others leave idle, so nobody can tell \
                 when there will be room."
            ));
        }
        lines.push(match e.ahead {
            0 => "No waiting job is ahead of it.".to_owned(),
            1 => "1 waiting job is considered before it.".to_owned(),
            n => format!("{n} waiting jobs are considered before it."),
        });
        lines.extend(Self::short_of_licenses(job, e));
        if let Some((most, until)) = e.switches {
            let switches = if most == 1 { "switch" } else { "switches" };
            let until = self.when(until);
            lines.push(format!(
                "There is room now on more than {most} leaf {switches}, which it takes from \
                 {until}."
            ));
        }
        let now = self.facts.view.now;
        let imminent = e.start.as_ref().is_some_and(|(at, _)| *at <= now + SOON);
        match &e.start {
            Some((_, nodes)) if imminent && e.after.is_empty() => {
                let nodes = text::node_list(&self.nodes(nodes));
                lines.push(format!("It is about to start on {nodes}."));
            }
            Some((_, nodes)) if imminent => {
                let nodes = text::node_list(&self.nodes(nodes));
                let have = if e.after.len() == 1 { "has" } else { "have" };
                lines.push(format!(
                    "It has its place on {nodes} and starts as soon as {} {have} left.",
                    self.several(&e.after)
                ));
            }
            Some((at, nodes)) => {
                let nodes = text::node_list(&self.nodes(nodes));
                lines.push(format!(
                    "It is expected to start at {} on {nodes}, if nobody submits anything more \
                     important and every job takes as long as it may.",
                    self.when(*at)
                ));
                if !e.after.is_empty() {
                    let ends = if e.after.len() == 1 { "ends" } else { "end" };
                    lines.push(format!(
                        "That becomes possible when {} {ends}.",
                        self.several(&e.after)
                    ));
                }
            }
            None if self.too_late(job) => lines.push(
                "It does not start any more: too little is left of its reservation.".to_owned(),
            ),
            None if !e.guest => lines.push(
                "Nobody can say when it will start: the jobs that hold what it needs have no \
                 time limit, or its nodes are out of service."
                    .to_owned(),
            ),
            None => {}
        }
        if changes.is_empty() && !imminent {
            changes.push("No single change to its request would let it start now.".to_owned());
        }
        lines.extend(changes);
        lines
    }

    /// The whole of what is said about one job. Each line goes through [`text::safe`], since
    /// the names in it are other people's text.
    pub(super) fn words(&self, r: &Report) -> String {
        let mut out = String::new();
        for line in self.lines(r) {
            out.push_str(&text::safe(&line));
            out.push('\n');
        }
        out
    }

    fn lines(&self, r: &Report) -> Vec<String> {
        let who = format!("Job {} ({}, {})", r.label, r.name, r.user);
        if let Some(over) = &r.over {
            let advice = r.advice.iter().map(|advice| format!("  {advice}"));
            return std::iter::once(format!("{who} {over}."))
                .chain(advice)
                .collect();
        }
        let mut out = vec![format!("{who} is waiting.")];
        for hold in &r.holds {
            out.push(format!("  It is {hold}."));
        }
        if let Some(begin) = r.begin {
            out.push(format!("  It may not start before {}.", self.when(begin)));
        }
        out.extend(self.reservation_lines(r));
        if r.any && r.needs.len() > 1 {
            out.push("  It waits for any one of these:".to_owned());
        }
        for need in &r.needs {
            let lead = if r.any && r.needs.len() > 1 {
                "    - "
            } else {
                "  It waits for "
            };
            let state = if need.state.is_empty() {
                String::new()
            } else {
                format!(", {}", need.state)
            };
            let never = if need.failed {
                ". That can no longer happen"
            } else {
                ""
            };
            out.push(format!("{lead}{}{state}{never}.", need.what));
        }
        let job = self.job(r.job);
        for e in &r.parts {
            let Some(job) = job else { break };
            if r.parts.len() > 1 {
                out.push(format!("  In partition {}:", self.partition(e.part)));
            } else if e.blocked.is_none() {
                let partition = self.partition(e.part);
                out.push(format!("  It waits for room in partition {partition}."));
            }
            let indent = if r.parts.len() > 1 { "    " } else { "  " };
            if let Some((constraint, fit)) = self.allowed(job, e.part) {
                out.push(if fit.is_empty() {
                    format!("{indent}No node there has what --constraint={constraint} asks for.")
                } else {
                    let fit = text::node_list(&fit);
                    format!("{indent}Its --constraint={constraint} allows only {fit} there.")
                });
            }
            let outlook = self.outlook(job, e).into_iter();
            out.extend(outlook.map(|line| format!("{indent}{line}")));
        }
        let said = !r.holds.is_empty() || r.begin.is_some() || !r.needs.is_empty();
        if !said && r.reservation.is_none() && r.parts.is_empty() {
            let reason = job.map_or("None", facts::reason);
            out.push(format!("  The controller gives as the reason: {reason}."));
        }
        out
    }

    /// The reservation a waiting job is to run in, or those of others that keep nodes from it.
    fn reservation_lines(&self, r: &Report) -> Vec<String> {
        let now = self.facts.view.now;
        let mine = r.reservation.iter().map(|(name, next)| match next {
            Some((from, _)) if *from > now => {
                let from = self.when(*from);
                format!("  It waits for its reservation {name}, which begins at {from}.")
            }
            Some((_, until)) => {
                let until = self.when(*until);
                format!("  It may start only in its reservation {name}, which lasts until {until}.")
            }
            None => format!(
                "  Its reservation {name} is gone. `scontrol update JobId={} ReservationName=` \
                 takes it out of it, and a name there moves it to another.",
                r.job
            ),
        });
        let others = r.kept.iter().map(|k| {
            let kind = if k.maintenance {
                " for maintenance"
            } else {
                ""
            };
            let when = if k.from <= now {
                format!("until {}", self.when(k.until))
            } else {
                let until = text::timestamp(k.until);
                format!("from {} until {until}", self.when(k.from))
            };
            format!(
                "  Reservation {}{kind} keeps {} from it {when}.",
                k.name, k.nodes
            )
        });
        mine.chain(others).collect()
    }
}
