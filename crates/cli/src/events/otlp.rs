//! `purr events --otlp URL`: each job as a trace and a few numbers as metrics, in the JSON
//! form of OTLP over HTTP. It is a follower of the events like any other: nothing in the
//! daemons knows of it.

mod http;
mod json;
mod metrics;
mod trace;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, VecDeque};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use purr_core::ids::JobId;
use purr_core::job::JobState;
use purr_core::msg::JobSel;
use purr_core::news::{News, NewsView, Step, What};
use purr_core::time::Time;
use purr_core::view::{HistoryFilter, JobFilter, JobsView};

use self::http::Collector;
use self::metrics::Counters;
use super::{CMD, Options, cause_name, listen};
use crate::ctl::{Controller, CtlError, Target};
use crate::facts::People;
use crate::text;

/// How often the metrics are sent, and waiting jobs are asked what they wait for.
const EVERY: Duration = Duration::from_secs(10);
/// Jobs that ended are gathered this long before their traces go out together.
const GATHERED: Duration = Duration::from_secs(1);
/// Of what could not be sent yet, in bytes; the oldest goes first.
const KEPT: usize = 16 << 20;
/// Jobs in one document.
const AT_ONCE: usize = 256;

const TRACES: &str = "/v1/traces";
const METRICS: &str = "/v1/metrics";

/// What is known and waits to be sent.
struct Exporter {
    collector: Collector,
    target: Target,
    controller: Option<Controller>,
    people: People,
    /// The name of the cluster.
    cluster: String,
    since: Time,
    counters: Counters,
    /// What each waiting job was last seen to wait for.
    waited: BTreeMap<JobId, &'static str>,
    /// When the end of an attempt was ordered, and why.
    ordered: BTreeMap<(JobId, u32), (Time, &'static str)>,
    /// Attempts that are over and whose traces are not yet made.
    over: Vec<(JobId, u32)>,
    /// How many records are asked for at once: fewer if the answer would be too long.
    at_once: usize,
    queue: VecDeque<(&'static str, String)>,
    /// The collector did not take what was sent last.
    failing: bool,
}

impl Exporter {
    fn new(collector: Collector, target: Target) -> Self {
        Self {
            collector,
            target,
            controller: None,
            people: People::default(),
            cluster: String::new(),
            since: text::now(),
            counters: Counters::default(),
            waited: BTreeMap::new(),
            ordered: BTreeMap::new(),
            over: Vec::new(),
            at_once: AT_ONCE,
            queue: VecDeque::new(),
            failing: false,
        }
    }

    /// Asks the controller, on a connection of its own that is made again if it was lost.
    fn ask<T>(
        &mut self,
        question: impl FnOnce(&mut Controller) -> Result<T, CtlError>,
    ) -> Result<T, CtlError> {
        let controller = match &mut self.controller {
            Some(controller) => controller,
            none => none.insert(self.target.try_connect()?),
        };
        let answered = question(controller);
        if answered.is_err() {
            self.controller = None;
        }
        answered
    }

    /// Notes what happened.
    fn take(&mut self, news: &News) {
        let What::Job {
            id, attempt, step, ..
        } = &news.what
        else {
            return;
        };
        match step {
            Step::Submitted(tasks) => {
                self.counters.submitted += u64::from(tasks.unwrap_or(1));
            }
            Step::Started { .. } => self.counters.started += 1,
            Step::Ending(cause) => {
                let why = cause_name(*cause);
                self.ordered.insert((*id, *attempt), (news.at, why));
            }
            Step::Requeued(_) => self.over.push((*id, *attempt)),
            Step::Finished { state, .. } => {
                *self.counters.finished.entry(state.name()).or_default() += 1;
                self.over.push((*id, *attempt));
            }
            _ => {}
        }
    }

    /// Makes the traces of attempts that are over, from their records.
    fn traces(&mut self) {
        while !self.over.is_empty() {
            let batch: Vec<(JobId, u32)> = self.over.iter().take(self.at_once).copied().collect();
            let filter = HistoryFilter {
                jobs: batch.iter().map(|&(id, _)| JobSel::job(id)).collect(),
                duplicates: true,
                ..HistoryFilter::default()
            };
            match self.ask(|c| c.history(filter)) {
                Ok(view) => {
                    // A measured attempt may carry hundreds of spans. Keep
                    // collector documents small even on a burst of exits.
                    let detailed = view.jobs.iter().any(|r| r.trace.is_some());
                    for chunk in batch.chunks(if detailed { 16 } else { AT_ONCE }) {
                        let body = self.document(&view, chunk);
                        self.queue.push_back((TRACES, body));
                    }
                    self.at_once = AT_ONCE;
                }
                // Too much for one answer: the ends of outputs come with records.
                Err(CtlError::Refused(_)) if batch.len() > 1 => {
                    self.at_once = batch.len() / 2;
                    continue;
                }
                Err(CtlError::Refused(why)) => {
                    eprintln!("{CMD}: warning: job {} is left out: {why}", batch[0].0);
                }
                // Asked again next time.
                Err(_) => return,
            }
            self.over.drain(..batch.len());
            for (id, attempt) in batch {
                self.ordered.remove(&(id, attempt));
                self.waited.remove(&id);
            }
        }
    }

    fn document(&mut self, view: &JobsView, batch: &[(JobId, u32)]) -> String {
        trace::document(&self.cluster, |j| {
            for &(id, attempt) in batch {
                let record = view
                    .jobs
                    .iter()
                    .find(|r| r.id == id && r.attempt == attempt);
                let Some(job) = record else {
                    continue;
                };
                if let Some(trace) = &job.trace {
                    self.counters.record(trace);
                }
                let seen = trace::Seen {
                    waited_for: self.waited.get(&id).copied(),
                    ending: self.ordered.get(&(id, attempt)).copied(),
                };
                let user = self.people.user(job.spec.cred.uid);
                trace::spans(j, &self.cluster, job, &view.names, &user, seen, view.now);
            }
        })
    }

    /// Looks at the queue and the nodes: for the numbers, and for why jobs wait.
    fn sample(&mut self) {
        let filter = JobFilter {
            states: vec![JobState::Pending, JobState::Running, JobState::Suspended],
            brief: true,
            ..JobFilter::default()
        };
        let Ok(jobs) = self.ask(|c| c.jobs(filter)) else {
            return;
        };
        for job in &jobs.jobs {
            if job.state == JobState::Pending && job.reason != purr_core::job::Reason::None {
                self.waited.insert(job.id, job.reason.name());
            }
        }
        let Ok(cluster) = self.ask(Controller::cluster) else {
            return;
        };
        let document = metrics::document(
            &self.cluster,
            self.since,
            jobs.now,
            &self.counters,
            &jobs.jobs,
            &cluster,
        );
        // The counts are cumulative, so only the newest is worth keeping.
        self.queue.retain(|(path, _)| *path != METRICS);
        self.queue.push_back((METRICS, document));
    }

    /// Sends what waits, oldest first, and keeps what the collector does not take.
    fn send(&mut self) {
        while let Some((path, body)) = self.queue.front() {
            if let Err(why) = self.collector.post(path, body) {
                if !self.failing {
                    eprintln!("{CMD}: warning: {why}; what cannot be sent is kept");
                    self.failing = true;
                }
                break;
            }
            if std::mem::take(&mut self.failing) {
                eprintln!("{CMD}: note: the collector takes what is sent again");
            }
            self.queue.pop_front();
        }
        let mut size: usize = self.queue.iter().map(|q| q.1.len()).sum();
        while size > KEPT && self.queue.len() > 1 {
            let dropped = self.queue.pop_front().map_or(0, |q| q.1.len());
            eprintln!("{CMD}: warning: too much waits for the collector; the oldest is dropped");
            size -= dropped;
        }
    }
}

/// Follows the events as `options` say and exports them to the collector at `url`.
pub(super) fn export(target: &Target, mut options: Options, url: &str) -> Result<(), String> {
    let extra = std::env::var("OTEL_EXPORTER_OTLP_HEADERS").unwrap_or_default();
    let collector = Collector::new(url, &extra)?;
    let mut exporter = Exporter::new(collector, target.clone());
    let config = exporter.ask(Controller::config);
    exporter.cluster = config.map(|c| c.name.clone()).map_err(|e| e.to_string())?;
    let follow = options.follow;
    let (tell, told) = mpsc::sync_channel::<Result<NewsView, String>>(64);
    let followed = target.clone();
    std::thread::spawn(move || {
        let end = listen(&followed, &mut options, |view| {
            tell.send(Ok(view.clone())).is_ok()
        });
        if let Err(e) = end {
            let _ = tell.send(Err(e.to_string()));
        }
    });
    let mut due = Instant::now();
    let mut gathered = None;
    loop {
        let next = gathered.map_or(due, |at: Instant| at.min(due));
        match told.recv_timeout(next.saturating_duration_since(Instant::now())) {
            Ok(Ok(view)) => {
                if let Some((from, to)) = view.gap {
                    eprintln!("{CMD}: warning: events {from} to {to} were missed");
                }
                for news in &view.news {
                    exporter.take(news);
                }
                if !exporter.over.is_empty() && gathered.is_none() {
                    gathered = Some(Instant::now() + GATHERED);
                }
            }
            Ok(Err(why)) => return Err(why),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let now = Instant::now();
        let tick = now >= due;
        if tick {
            exporter.sample();
            due = now + EVERY;
            // What the controller could not be asked about last time.
            gathered = gathered.or_else(|| (!exporter.over.is_empty()).then_some(now));
        }
        if gathered.is_some_and(|at| now >= at) {
            exporter.traces();
            gathered = None;
        }
        // A collector that fails is not tried for every event, only now and then.
        if tick || !exporter.failing {
            exporter.send();
        }
    }
    // Everything that was to be told has been.
    exporter.traces();
    exporter.sample();
    exporter.send();
    if follow || (exporter.queue.is_empty() && exporter.over.is_empty()) {
        Ok(())
    } else {
        Err("not everything could be exported".to_owned())
    }
}
