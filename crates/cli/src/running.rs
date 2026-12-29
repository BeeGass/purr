//! The steps of running jobs as their nodes measure them when asked, for `sstat` and `sacct`.
//! A step on several nodes is put together from what each of them says.

use std::collections::BTreeMap;
use std::io;

use purr_core::ids::JobId;
use purr_core::job::{Exit, Job, JobState, Step, StepId, Usage};
use purr_core::msg::JobSel;
use purr_core::state::merge_step;
use purr_core::step::{FromStep, Knock, NodeUsage, StepUsage, TaskUsage};
use purr_core::time::Time;
use purr_core::view::JobsView;

use crate::ctl::Target;
use crate::reach;

/// What the nodes of one job say, by the name of the node.
pub(crate) struct Heard {
    pub(crate) nodes: Vec<(String, NodeUsage)>,
    /// Those that could not be asked, and why.
    pub(crate) failed: Vec<(String, String)>,
}

/// Asks every node of a job about its steps; with `over`, about those that are done, too.
pub(crate) fn ask(home: &Target, job: JobId, nodes: &[&str], over: bool) -> Heard {
    let mut heard = Heard {
        nodes: Vec::new(),
        failed: Vec::new(),
    };
    for &node in nodes {
        let legacy = || reach::ask(home, node, &Knock::StepUsage { job, over });
        let response = if over {
            match reach::ask(home, node, &Knock::MeasuredSteps(job)) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::UnexpectedEof
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::BrokenPipe
                    ) =>
                {
                    legacy()
                }
                other => other,
            }
        } else {
            legacy()
        };
        let why = match response {
            Ok(FromStep::StepUsage(usage) | FromStep::MeasuredSteps(usage)) => {
                heard.nodes.push((node.to_owned(), *usage));
                continue;
            }
            Ok(FromStep::Refused(why)) => why,
            Ok(_) => "Unexpected message received".to_owned(),
            Err(e) => why(&e),
        };
        heard.failed.push((node.to_owned(), why));
    }
    heard
}

fn why(e: &io::Error) -> String {
    // A daemon or shepherd of an older version hangs up on what it does not know.
    if e.kind() == io::ErrorKind::UnexpectedEof {
        "the node hung up; its daemon or the job may run an older version".to_owned()
    } else {
        e.to_string()
    }
}

/// A running step, put together.
#[derive(Clone, Debug)]
pub(crate) struct Running {
    pub(crate) id: StepId,
    pub(crate) name: String,
    pub(crate) start: Time,
    pub(crate) stopped: bool,
    pub(crate) ntasks: u32,
    pub(crate) cpus: u32,
    /// The nodes that have a part, in the order of the job.
    pub(crate) nodes: Vec<String>,
    /// The tasks with the node of each.
    pub(crate) tasks: Vec<(String, TaskUsage)>,
    /// Peak GPU memory in MB and GPU time in microseconds, where the step has them.
    pub(crate) gpu: Option<(u64, u64)>,
}

impl Running {
    fn new(part: &StepUsage) -> Self {
        Self {
            id: part.id,
            name: part.name.clone(),
            start: part.start,
            stopped: part.stopped,
            ntasks: part.ntasks,
            cpus: 0,
            nodes: Vec::new(),
            tasks: Vec::new(),
            gpu: None,
        }
    }

    fn add(&mut self, node: &str, part: &StepUsage) {
        self.start = self.start.min(part.start);
        self.stopped |= part.stopped;
        self.cpus += part.cpus;
        // A part without tasks only holds the step's place on the job's first node.
        if !part.tasks.is_empty() {
            self.nodes.push(node.to_owned());
        }
        let here = part.tasks.iter().map(|t| (node.to_owned(), t.clone()));
        self.tasks.extend(here);
        if let Some((memory, time)) = part.gpu {
            let (m, t) = self.gpu.unwrap_or_default();
            self.gpu = Some((m.max(memory), t + time));
        }
    }
}

/// The running steps that the nodes told of, by their ids.
pub(crate) fn steps(heard: &Heard) -> Vec<Running> {
    let mut steps: BTreeMap<StepId, Running> = BTreeMap::new();
    for (node, usage) in &heard.nodes {
        for part in &usage.steps {
            let step = steps.entry(part.id).or_insert_with(|| Running::new(part));
            step.add(node, part);
        }
    }
    steps.into_values().collect()
}

/// Puts the steps of a running job into its record, as `sacct` shows them: those that are
/// done, and those that run, of which only how long they have run is known.
pub(crate) fn fill(job: &mut Job, heard: &Heard, now: Time) {
    let mut all = job.steps.clone();
    for (_, usage) in &heard.nodes {
        for done in &usage.over {
            merge_step(&mut all, done);
        }
    }
    for step in steps(heard) {
        all.retain(|s| s.id != step.id);
        all.push(Step {
            id: step.id,
            name: step.name.clone(),
            start: step.start,
            end: now,
            exit: Exit::default(),
            state: if step.stopped {
                JobState::Suspended
            } else {
                JobState::Running
            },
            tasks: step.ntasks,
            cpus: step.cpus,
            nodes: step.nodes.len().max(1) as u32,
            usage: Usage::default(),
        });
    }
    all.sort_by_key(|s| s.id);
    job.steps = all;
}

/// The running job that is meant by `sel`, as `view` of it has it, or why none is.
pub(crate) fn named<'a>(view: &'a JobsView, sel: &JobSel) -> Result<&'a Job, &'static str> {
    let holds = |j: &&Job| matches!(j.state, JobState::Running | JobState::Suspended);
    let jobs = || view.jobs.iter().map(|j| &**j);
    let exact = jobs().filter(|j| j.id == sel.job);
    if let Some(job) = exact.chain(jobs()).find(holds) {
        return Ok(job);
    }
    Err(match jobs().next() {
        None => "Invalid job id specified",
        Some(j) if j.state == JobState::Pending => "Job is pending execution",
        Some(_) => "Job/step already completing or completed",
    })
}

#[cfg(test)]
pub(crate) mod tests;
