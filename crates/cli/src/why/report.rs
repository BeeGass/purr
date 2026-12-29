//! What there is to say about a job, gathered from what the controller answered.

use std::fmt::Write as _;
use std::sync::Arc;

use purr_core::cluster::NodeAdmin;
use purr_core::ids::PartIdx;
use purr_core::job::{Hold, Job, JobState, Reason};
use purr_core::outcome;
use purr_core::sched::Explanation;
use purr_core::spec::DepTerm;
use purr_core::view::NodeView;

use super::{Kept, Missing, Need, Report, SOON, World};
use crate::facts;
use crate::text;

impl<'a> World<'a> {
    /// `--constraint` and the nodes of a partition that have it: free nodes without it do not
    /// help the job.
    pub(super) fn allowed(&self, job: &Job, part: PartIdx) -> Option<(String, Vec<&'a str>)> {
        let constraint = job.spec.res.constraint.as_ref()?;
        let config = self.facts.config?;
        let name = self.partition(part);
        let members = &config.partitions.iter().find(|p| p.name == name)?.nodes;
        let fit = config.nodes.iter();
        let fit = fit.filter(|n| members.contains(&n.name) && constraint.matches(&n.features));
        let fit = fit.map(|n| n.name.as_str()).collect();
        Some((constraint.to_string(), fit))
    }

    /// The nodes out of service that a job could use in a partition.
    pub(super) fn missing(&self, e: &Explanation) -> Vec<Missing<'a>> {
        let mut missing: Vec<Missing<'a>> = Vec::new();
        let named = |n: &&NodeView| e.missing.binary_search(&n.node).is_ok();
        for node in self.cluster.nodes.iter().filter(named) {
            let state = match node.status.admin {
                NodeAdmin::Drain => "drained",
                NodeAdmin::Down => "down",
                NodeAdmin::Soak => "in soak",
                NodeAdmin::Quarantine => "quarantined",
                NodeAdmin::Up if !node.responding => "not answering",
                NodeAdmin::Up => continue,
            };
            let reason = node.status.reason.as_ref();
            let reason = reason.map_or("", |r| r.text.as_str());
            let same = |m: &&mut Missing<'_>| (m.state, m.reason) == (state, reason);
            match missing.iter_mut().find(same) {
                Some(group) => group.nodes.push(&node.config.name),
                None => missing.push(Missing {
                    nodes: vec![&node.config.name],
                    state,
                    reason,
                }),
            }
        }
        missing
    }

    /// What a job that another waits for is doing.
    fn doing(&self, job: &Job) -> String {
        match job.state {
            JobState::Pending => format!("pending ({})", facts::reason(job)),
            JobState::Running => format!("running on {}", self.facts.node_list(job)),
            JobState::Suspended => "suspended".to_owned(),
            JobState::Completed => "completed".to_owned(),
            state => format!("over: {} {}", state.name(), text::exit_pair(job.exit)),
        }
    }

    /// The reservations that nodes of its partitions are in while the job would run, if it
    /// started now.
    fn kept_from(&self, job: &Job, parts: &[Explanation]) -> Vec<Kept> {
        let now = self.facts.view.now;
        let starts = |e: &Explanation| e.start.as_ref().is_some_and(|(at, _)| *at <= now + SOON);
        let Some(config) = self.facts.config.filter(|_| !parts.iter().any(starts)) else {
            return Vec::new();
        };
        let theirs: Vec<&str> = parts.iter().map(|e| self.partition(e.part)).collect();
        let theirs = config
            .partitions
            .iter()
            .filter(|p| theirs.contains(&&*p.name));
        let theirs: Vec<&String> = theirs.flat_map(|p| &p.nodes).collect();
        let kept = self.cluster.reservations.iter().filter_map(|r| {
            let (from, until) = r.period.next(now)?;
            let nodes = r.nodes.iter().filter(|n| theirs.contains(n));
            let nodes: Vec<&str> = nodes
                .filter(|n| !job.spec.res.exclude.contains(n))
                .map(String::as_str)
                .collect();
            let meets = (from - now).secs() < job.limit.secs() || job.limit.is_unlimited();
            (meets && !nodes.is_empty()).then(|| Kept {
                name: r.name.clone(),
                nodes: text::node_list(&nodes),
                from,
                until,
                maintenance: r.maintenance,
            })
        });
        kept.collect()
    }

    fn need(&self, job: &Job, unmet: &facts::Unmet<'_>) -> Need {
        let target = match unmet.term {
            DepTerm::After(t, _)
            | DepTerm::AfterAny(t)
            | DepTerm::AfterOk(t)
            | DepTerm::AfterNotOk(t)
            | DepTerm::AfterCorr(t)
            | DepTerm::AfterIf(t, _) => Some(t.job),
            DepTerm::Singleton => None,
        };
        let task = unmet.on.split_once('_').and_then(|(_, t)| t.parse().ok());
        let jobs = &self.facts.view.jobs;
        let of = |j: &&Arc<Job>| {
            let array = j.array.filter(|a| Some(a.base) == target);
            let same = Some(j.id) == target && task.is_none();
            same || array.is_some_and(|a| task.is_none_or(|t: u32| a.task == t))
        };
        let others: Vec<&Job> = jobs.iter().filter(of).map(|j| &**j).collect();
        let mut state = match others[..] {
            [] if target.is_none() => String::new(),
            [] => "of which there is no record".to_owned(),
            [one] => format!("which is {}", self.doing(one)),
            _ => {
                // exhaustive-ok: slice pattern for 2+ jobs in array
                let over = others.iter().filter(|j| j.state.is_final()).count();
                format!("of which {over} of {} tasks are over", others.len())
            }
        };
        // What it found, for a condition about that.
        if let (DepTerm::AfterIf(..), [one]) = (unmet.term, &others[..])
            && one.state.is_final()
        {
            let found: Vec<String> = outcome::of(&one.spec.labels)
                .map(|(key, value)| format!("{key}={}", text::safe(value)))
                .collect();
            let found = if found.is_empty() {
                "nothing".to_owned()
            } else {
                found.join(" ")
            };
            let _ = write!(state, " and recorded {found}");
        }
        let on = &unmet.on;
        let (kind, what) = match unmet.term {
            DepTerm::After(_, delay) if delay.secs() > 0 => (
                "after",
                format!(
                    "job {on} to have been running for {}",
                    text::long_duration(delay.secs())
                ),
            ),
            DepTerm::After(..) => ("after", format!("job {on} to start")),
            DepTerm::AfterAny(_) => ("afterany", format!("job {on} to end")),
            DepTerm::AfterOk(_) => ("afterok", format!("job {on} to end successfully")),
            DepTerm::AfterNotOk(_) => ("afternotok", format!("job {on} to fail")),
            DepTerm::AfterCorr(_) => (
                "aftercorr",
                format!("the same task of job {on} to end successfully"),
            ),
            DepTerm::AfterIf(_, conditions) => (
                "afterif",
                format!(
                    "job {on} to end successfully with {}",
                    outcome::written(conditions)
                ),
            ),
            DepTerm::Singleton => (
                "singleton",
                format!("every earlier job of yours called {} to end", job.spec.name),
            ),
        };
        Need {
            kind,
            on: unmet.on.clone(),
            what,
            state,
            failed: unmet.failed,
        }
    }

    pub(super) fn report(&self, job: &'a Job, label: String, parts: Vec<Explanation>) -> Report {
        let spec = &job.spec;
        let waiting = job.state == JobState::Pending && job.ending.is_none();
        let mut report = Report {
            job: job.id,
            label,
            name: spec.name.clone(),
            user: self.facts.user(spec.cred.uid),
            state: facts::state(job).0,
            over: (!waiting).then(|| self.over(job)),
            advice: self.advice(job),
            holds: Vec::new(),
            begin: None,
            needs: Vec::new(),
            any: spec.dependency.as_ref().is_some_and(|d| !d.all),
            parts,
            reservation: None,
            kept: Vec::new(),
        };
        if !waiting {
            return report;
        }
        match &spec.res.reservation {
            Some(name) => {
                let mut all = self.cluster.reservations.iter();
                let found = all.find(|r| r.name == *name);
                let next = found.and_then(|r| r.period.next(self.facts.view.now));
                report.reservation = Some((name.clone(), next));
            }
            None => report.kept = self.kept_from(job, &report.parts),
        }
        let release = format!("`scontrol release {}` lets it go", job.id);
        match job.hold {
            Some(Hold::User) => report.holds.push(format!("held by its owner; {release}")),
            Some(Hold::SpecialExit) => report.holds.push(format!(
                "exit code {} matched RequeueExitHold. {release}",
                job.exit.code
            )),
            Some(Hold::Admin) => report.holds.push(format!(
                "held by an administrator, and only an administrator can release it: {release}"
            )),
            None => {}
        }
        if job.reason == Reason::JobLaunchFailure || job.reason == Reason::JobRequeuedHeld {
            report
                .holds
                .push(format!("automatic retry limit reached. {release}"));
        }
        // A requeued job waits a moment before it may start again.
        let begin = spec.begin.max(Some(job.eligible));
        report.begin = begin.filter(|t| *t > self.facts.view.now);
        let unmet = self.facts.unmet(job);
        report.needs = unmet.iter().map(|u| self.need(job, u)).collect();
        report
    }
}
