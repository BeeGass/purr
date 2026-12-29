use purr_core::step::{NodeUsage, StepUsage, TaskUsage};

use super::*;

fn part(id: StepId, tasks: &[u32]) -> StepUsage {
    StepUsage {
        id,
        name: "x".into(),
        start: Time(1000),
        stopped: false,
        ntasks: 4,
        cpus: tasks.len() as u32 * 2,
        tasks: tasks
            .iter()
            .map(|&task| TaskUsage {
                task,
                ..TaskUsage::default()
            })
            .collect(),
        gpu: None,
    }
}

fn done(id: StepId, state: JobState) -> Step {
    Step {
        id,
        name: "x".into(),
        start: Time(1000),
        end: Time(2000),
        exit: Exit::default(),
        state,
        tasks: 2,
        cpus: 2,
        nodes: 1,
        usage: Usage::default(),
    }
}

fn heard(nodes: Vec<(&str, NodeUsage)>) -> Heard {
    Heard {
        nodes: nodes.into_iter().map(|(n, u)| (n.to_owned(), u)).collect(),
        failed: Vec::new(),
    }
}

#[test]
fn a_step_on_two_nodes_is_one_step() {
    let usage = |tasks: &[u32]| NodeUsage {
        steps: vec![part(StepId::Num(1), tasks)],
        over: Vec::new(),
    };
    // The first node of the job numbers a step that runs elsewhere without tasks of its own.
    let heard = heard(vec![
        ("n0", usage(&[])),
        ("n1", usage(&[0, 1])),
        ("n2", usage(&[2, 3])),
    ]);
    let steps = steps(&heard);
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].nodes, ["n1", "n2"]);
    assert_eq!(steps[0].cpus, 8);
    assert_eq!(steps[0].tasks.len(), 4);
    assert_eq!(steps[0].tasks[3].0, "n2");
}

#[test]
fn a_step_that_still_runs_somewhere_runs() {
    let running = NodeUsage {
        steps: vec![part(StepId::Num(0), &[1])],
        over: vec![done(StepId::Batch, JobState::Completed)],
    };
    let over = NodeUsage {
        steps: Vec::new(),
        over: vec![done(StepId::Num(0), JobState::Completed)],
    };
    let mut job = test_job();
    fill(
        &mut job,
        &heard(vec![("n0", over), ("n1", running)]),
        Time(5000),
    );
    let steps: Vec<(StepId, JobState)> = job.steps.iter().map(|s| (s.id, s.state)).collect();
    assert_eq!(
        steps,
        [
            (StepId::Batch, JobState::Completed),
            (StepId::Num(0), JobState::Running)
        ]
    );
    // What runs has no figures yet, only how long it has run.
    assert_eq!(job.steps[1].end, Time(5000));
    assert_eq!(job.steps[1].usage, Usage::default());
}

pub(crate) fn test_job() -> Job {
    Job {
        id: purr_core::ids::JobId(1),
        array: None,
        spec: std::sync::Arc::default(),
        parts: Vec::new(),
        state: JobState::Running,
        ending: None,
        reason: purr_core::job::Reason::None,
        note: None,
        hold: None,
        priority: 0,
        priority_fixed: false,
        submit: Time(0),
        eligible: Time(0),
        start: Some(Time(1000)),
        end: None,
        limit: purr_core::time::Span::UNLIMITED,
        uncut: None,
        attempt: 0,
        launch_failures: 0,
        alloc: None,
        active: purr_core::bits::BitSet::new(),
        exit: Exit::default(),
        cancelled_by: None,
        usage: Usage::default(),
        steps: Vec::new(),
        tail: None,
        machines: Vec::new(),
        node_end: purr_core::job::NodeEnd::Ended,
        suspended: None,
        suspended_for: purr_core::time::Span(0),
        work: None,
        trace: None,
        accrual: None,
        suspend_cause: None,
        resumed_at: None,
    }
}
