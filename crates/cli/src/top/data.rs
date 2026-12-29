//! What the controller and the nodes are asked, and what of it the screen shows. The rows come
//! from the same facts as those of `squeue`, the GPUs from `purr gpus` and the reasons from
//! `purr why`.

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::time::{Duration, Instant};

use purr_core::cluster::{ClusterConfig, NodeAdmin};
use purr_core::ids::{JobId, Run};
use purr_core::job::{Job, JobState};
use purr_core::msg::{ApiError, JobSel, Reply, Request, SignalScope};
use purr_core::news::NewsFilter;
use purr_core::spec::TaskRange;
use purr_core::step::{FromStep, Knock, RunUsage};
use purr_core::view::{Answer, ClusterView, JobFilter, JobsView, Query};
use purr_net::{Conn, paths};

use super::model::{Action, Away, Detail, Row, Shot, Totals, Used};
use super::output;
use crate::ctl::{self, Controller, CtlError, Target};
use crate::facts::{self, Facts, People, Stream, Tres};
use crate::{gpus, why};

/// How long a node may take to say what its jobs use.
const NODE_PATIENCE: Duration = Duration::from_secs(1);
/// Nodes asked at once; the jobs on the others show no usage.
const NODES: usize = 16;
/// The CPU time between two answers says how busy a job is, but not if they are this close.
const APART: Duration = Duration::from_millis(500);

/// Where the answers come from.
pub(super) struct Source {
    target: Target,
    ctl: Option<Controller>,
    /// The connection that follows the events, and how far it got.
    news: Option<Controller>,
    position: Option<u64>,
    pub(super) people: People,
    config: Option<Box<ClusterConfig>>,
    /// The CPU time of each run at the answer before, when that was, and what it came to.
    samples: HashMap<Run, (u64, Instant, Option<f64>)>,
    /// The node whose daemon is on this host.
    local: Option<String>,
}

impl Source {
    pub(super) fn new(target: Target) -> Self {
        let local = target
            .is_own()
            .then(|| paths::local_node(&paths::find_run_dir()))
            .flatten();
        Self {
            target,
            ctl: None,
            news: None,
            position: None,
            people: People::default(),
            config: None,
            samples: HashMap::new(),
            local,
        }
    }

    /// The connection for questions and requests, made anew if it was lost.
    fn ctl(&mut self) -> Result<&mut Controller, CtlError> {
        let ctl = match self.ctl.take() {
            Some(ctl) => ctl,
            None => self.target.try_connect()?,
        };
        Ok(self.ctl.insert(ctl))
    }

    /// Asks with the connection, which is dropped if it fails.
    fn with<T>(
        &mut self,
        ask: impl FnOnce(&mut Controller) -> Result<T, CtlError>,
    ) -> Result<T, CtlError> {
        let answer = ask(self.ctl()?);
        if matches!(answer, Err(CtlError::Unreachable(_))) {
            self.ctl = None;
        }
        answer
    }

    /// The queue, the GPUs, the nodes out of service and what is taken.
    pub(super) fn shot(&mut self) -> Result<Shot, CtlError> {
        if self.config.is_none() {
            self.config = Some(self.with(Controller::config)?);
        }
        let filter = JobFilter {
            states: vec![JobState::Pending, JobState::Running, JobState::Suspended],
            brief: true,
            ..JobFilter::default()
        };
        let view = self.with(|c| c.jobs(filter))?;
        // Jobs that are ending still hold what they held, and `squeue` shows them.
        let ending = JobFilter {
            states: vec![
                JobState::Cancelled,
                JobState::Failed,
                JobState::Completed,
                JobState::Timeout,
                JobState::NodeFail,
                JobState::Preempted,
                JobState::OutOfMemory,
            ],
            brief: true,
            ..JobFilter::default()
        };
        let mut view = view;
        let ended = self.with(|c| c.jobs(ending))?;
        let ended = ended.jobs.into_iter().filter(|j| j.ending.is_some());
        view.jobs.extend(ended);
        view.jobs.sort_by_key(|j| j.id);
        let cluster = self.with(Controller::cluster)?;
        Ok(shot(&view, &cluster, self.config.as_deref(), &self.people))
    }

    /// What the runs on these nodes use, as far as their daemons can say.
    pub(super) fn usage(&mut self, nodes: &BTreeSet<String>) -> HashMap<Run, Used> {
        let mut summed: HashMap<Run, (u64, u64)> = HashMap::new();
        for node in nodes.iter().take(NODES) {
            let Ok(list) = self.node(node) else {
                continue;
            };
            for used in list {
                let entry = summed.entry(used.run).or_default();
                entry.0 = entry.0.saturating_add(used.cpu_us);
                entry.1 = entry.1.saturating_add(used.mem_kb);
            }
        }
        let now = Instant::now();
        let mut used = HashMap::new();
        for (run, (cpu_us, mem_kb)) in summed {
            let (before, at, rate) = self.samples.entry(run).or_insert((cpu_us, now, None));
            let apart = now.duration_since(*at);
            if apart >= APART {
                let micros = cpu_us.saturating_sub(*before) as f64;
                *rate = Some(micros / apart.as_micros() as f64);
                (*before, *at) = (cpu_us, now);
            }
            let cores = *rate;
            used.insert(
                run,
                Used {
                    cores,
                    mem_mb: mem_kb / 1024,
                },
            );
        }
        self.samples.retain(|run, _| used.contains_key(run));
        used
    }

    /// Asks one node's daemon what its runs use.
    fn node(&self, name: &str) -> io::Result<Vec<RunUsage>> {
        let mut conn = if self.local.as_deref() == Some(name) {
            Conn::connect(&paths::node(&paths::find_run_dir()))?
        } else {
            self.target.node(name)?
        };
        conn.stream().set_read_timeout(Some(NODE_PATIENCE))?;
        conn.stream().set_write_timeout(Some(NODE_PATIENCE))?;
        conn.send(&Knock::Usage)?;
        match conn.recv::<FromStep>()? {
            Some(FromStep::Usage(used)) => Ok(used),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }

    /// Why a job waits, or what became of it, and the end of its output.
    pub(super) fn detail(&mut self, id: JobId) -> Result<Detail, CtlError> {
        let sel = JobSel::job(id);
        let view = self.with(|c| c.look_up(vec![sel.clone()]))?;
        let why = self.with(|c| why::words_for(c, sel))?;
        let facts = Facts {
            view: &view,
            config: self.config.as_deref(),
            people: &self.people,
        };
        let job = view.jobs.iter().find(|j| j.id == id);
        let (directory, path) = job.map_or_else(Default::default, |job| {
            (job.spec.cwd.clone(), output_path(&facts, job))
        });
        let output = if path.is_empty() {
            Err("its output goes to the command that started it".to_owned())
        } else {
            output::tail(&path)
        };
        Ok(Detail {
            why: why.lines().map(str::to_owned).collect(),
            directory,
            path,
            output,
        })
    }

    /// Cancels, holds or releases, and says what came of it.
    pub(super) fn act(&mut self, action: &Action) -> String {
        let (sel, done, request) = match action {
            Action::Undo => return self.undo(),
            Action::Cancel(sel) => (
                sel,
                "cancelled",
                Request::Cancel {
                    jobs: vec![sel.clone()],
                    signal: None,
                    scope: SignalScope::Steps,
                },
            ),
            Action::Hold(sel) => (
                sel,
                "held",
                Request::Hold {
                    jobs: vec![sel.clone()],
                    as_user: false,
                },
            ),
            Action::Release(sel) => (sel, "released", Request::Release(vec![sel.clone()])),
        };
        let failed = |e: &ApiError| format!("job {sel}: {}", e.code.text());
        match self.with(|c| c.request(request)) {
            Ok(Reply::Failed(list)) => list.first().map_or_else(
                || {
                    let back = if done == "cancelled" {
                        "; u takes it back"
                    } else {
                        ""
                    };
                    format!("job {sel} {done}{back}")
                },
                |(_, e)| failed(e),
            ),
            Ok(Reply::Refused(e)) => failed(&e),
            Ok(_) => "the controller answered something unexpected".to_owned(),
            Err(why) => why.to_string(),
        }
    }

    fn undo(&mut self) -> String {
        match self.with(|c| c.request(Request::Undo(Vec::new()))) {
            Ok(Reply::Undone { back, failed }) => match (&back[..], failed.first()) {
                ([job], _) => format!("job {} is back", job.job),
                ([], Some((sel, why))) => format!("job {sel}: {}", why.code.text()),
                (jobs, _) => format!("{} jobs are back", jobs.len()),
            },
            Ok(Reply::Refused(why)) => ctl::detail(&why).unwrap_or(why.code.text()).to_owned(),
            Ok(_) => "the controller answered something unexpected".to_owned(),
            Err(why) => why.to_string(),
        }
    }

    /// Starts to follow the events, from where it left off.
    pub(super) fn follow(&mut self) -> Result<(), CtlError> {
        let mut ctl = self.target.try_connect()?;
        let filter = NewsFilter {
            since: self.position,
            ..NewsFilter::default()
        };
        let Answer::News(view) = ctl.ask(Query::News(filter))? else {
            return Err(CtlError::Unexpected);
        };
        self.position = Some(view.position);
        self.news = Some(ctl);
        Ok(())
    }

    /// The connection to watch for events.
    pub(super) fn following(&self) -> Option<&Controller> {
        self.news.as_ref()
    }

    /// Takes what the controller said and tells whether something happened. A lost
    /// connection is given up, to be made again.
    pub(super) fn hear(&mut self) -> bool {
        let Some(news) = &mut self.news else {
            return false;
        };
        let Ok(Answer::News(view)) = news.answer() else {
            self.news = None;
            return false;
        };
        self.position = Some(view.position);
        !view.news.is_empty() || view.gap.is_some()
    }
}

/// The file that a job writes to, or nothing for one whose output goes to its command.
fn output_path(facts: &Facts<'_>, job: &Job) -> String {
    let pattern = facts::stream_pattern(job, Stream::Out);
    if pattern.is_empty() {
        return pattern;
    }
    facts.expand(job, &pattern)
}

/// `gpu:1`, `shard:8`: the generic resources of a job, without their models.
fn gres(tres: &Tres) -> String {
    let each = tres.gres.iter().filter_map(|(name, count)| {
        let name = name.strip_prefix("gres/")?;
        (!name.contains(':')).then(|| format!("{name}:{count}"))
    });
    each.collect::<Vec<_>>().join(",")
}

/// The indices as ranges, to name tasks of an array.
fn ranges(tasks: &[u32]) -> Vec<TaskRange> {
    let mut ranges: Vec<TaskRange> = Vec::new();
    for &task in tasks {
        match ranges.last_mut() {
            Some(range) if range.last + 1 == task => range.last = task,
            _ => ranges.push(TaskRange {
                first: task,
                last: task,
                step: 1,
            }),
        }
    }
    ranges
}

/// The lines of the queue: running jobs first, the oldest on top, then the waiting ones, those
/// that are expected soonest on top and then by priority.
pub(super) fn rows(view: &JobsView, config: Option<&ClusterConfig>, people: &People) -> Vec<Row> {
    let facts = Facts {
        view,
        config,
        people,
    };
    let mut rows: Vec<(u32, Row)> = facts::rows(&view.jobs, true)
        .into_iter()
        .map(|row| {
            let job = row.job;
            let (sel, reason) = match (&row.folded, job.array) {
                (Some((tasks, reasons)), Some(array)) => (
                    JobSel {
                        job: array.base,
                        tasks: Some(ranges(tasks)),
                    },
                    reasons.join(","),
                ),
                (_, Some(array)) => (
                    JobSel {
                        job: array.base,
                        tasks: Some(ranges(&[array.task])),
                    },
                    facts::reason(job).to_owned(),
                ),
                _ => (JobSel::job(job.id), facts::reason(job).to_owned()),
            };
            let (word, code) = facts::state(job);
            let tres = job
                .alloc
                .as_ref()
                .map_or_else(|| facts.requested(job), |alloc| facts.held(alloc));
            let line = Row {
                sel,
                id: job.id,
                label: facts.id_text(&row, 32),
                user: people.user(job.spec.cred.uid),
                uid: job.spec.cred.uid,
                name: job.spec.name.clone(),
                state: job.state,
                word,
                code,
                reason,
                held: job.hold.is_some(),
                start: facts.start(job),
                limit: job.limit,
                stopped: (job.suspended_for, job.suspended),
                cpus: facts.cpus(job),
                mem_mb: tres.mem_mb,
                gres: gres(&tres),
                nodes: facts.node_list(job),
                run: job.run(),
            };
            (job.priority, line)
        })
        .collect();
    rows.sort_by_key(|(priority, row)| {
        let queued = row.state == JobState::Pending;
        let soonest = queued.then_some(row.start).flatten();
        let soonest = soonest.map_or(i64::MAX, |t| t.0);
        let first = if queued {
            soonest
        } else {
            row.start.map_or(0, |t| t.0)
        };
        (queued, first, std::cmp::Reverse(*priority), row.id)
    });
    rows.into_iter().map(|(_, row)| row).collect()
}

/// The nodes that take no new jobs, and why.
fn away(cluster: &ClusterView, people: &People) -> Vec<Away> {
    let nodes = cluster.nodes.iter();
    let away = nodes.filter_map(|node| {
        let state = match node.status.admin {
            NodeAdmin::Drain => "drained",
            NodeAdmin::Down => "down",
            NodeAdmin::Soak => "in soak",
            NodeAdmin::Quarantine => "quarantined",
            NodeAdmin::Up if !node.responding => "not answering",
            NodeAdmin::Up => return None,
        };
        let reason = node.status.reason.as_ref();
        Some(Away {
            node: node.config.name.clone(),
            state,
            reason: reason.map(|r| r.text.clone()).unwrap_or_default(),
            by: reason.map(|r| (people.user(r.uid), r.at)),
        })
    });
    away.collect()
}

fn totals(view: &JobsView, cluster: &ClusterView) -> Totals {
    let jobs = view.jobs.iter();
    let holds = |j: &&std::sync::Arc<Job>| {
        matches!(j.state, JobState::Running | JobState::Suspended) || j.ending.is_some()
    };
    let mut totals = Totals {
        running: jobs.clone().filter(holds).count(),
        waiting: jobs.filter(|j| j.state == JobState::Pending).count(),
        ..Totals::default()
    };
    for node in &cluster.nodes {
        totals.cpus.0 += u64::from(node.alloc_cpus);
        totals.cpus.1 += u64::from(node.config.cpus());
        totals.mem_mb.0 += node.alloc_mem_mb;
        totals.mem_mb.1 += node.config.mem_mb;
        for (at, device) in node.config.devices.iter().enumerate() {
            if device.kind == "gpu" {
                let held = node.alloc_devices.get(at).is_some_and(|&units| units > 0);
                totals.gpus.0 += u64::from(held);
                totals.gpus.1 += 1;
            }
        }
    }
    totals
}

/// What the screen shows of these answers.
pub(super) fn shot(
    view: &JobsView,
    cluster: &ClusterView,
    config: Option<&ClusterConfig>,
    people: &People,
) -> Shot {
    Shot {
        cluster: cluster.name.clone(),
        now: view.now,
        rows: rows(view, config, people),
        cards: gpus::cards(cluster, view, None, people),
        out: away(cluster, people),
        totals: totals(view, cluster),
    }
}
