use purr_core::step::StepNode;

use super::*;

fn words(line: &str) -> Vec<String> {
    line.split_whitespace().map(str::to_owned).collect()
}

fn refused(line: &str) -> String {
    match parse(words(line)) {
        Err(Stop::Fail(why)) => why,
        other => panic!("{line}: {other:?}"),
    }
}

#[test]
fn a_step_is_named_and_filtered() {
    let (options, job) = parse(words("-l --output-filter 2 5_3.1")).unwrap();
    assert_eq!(job, grammar::job_sel("5_3").unwrap());
    assert!(options.label && !options.layout);
    assert_eq!(
        (options.step, options.output, options.input),
        (1, Some(2), None)
    );
    assert!(parse(words("--layout 7.0")).unwrap().0.layout);
}

#[test]
fn what_cannot_be_joined_is_refused_as_slurm_does() {
    for line in ["", "7.0 8.0"] {
        assert!(refused(line).contains("too many parameters\nUsage: sattach"));
    }
    for line in ["7", "7.x", "x.0"] {
        assert!(refused(line).contains("Failed to parse stepid from command line options"));
    }
    for line in ["7.batch", "7.extern"] {
        assert!(refused(line).contains("Cannot be used with extern or batch steps"));
    }
    assert!(refused("--input-filter x 7.0").contains("Invalid numeric value \"x\""));
    assert!(refused("--pty --input-filter 0 7.0").contains("--pty cannot be used with"));
}

#[test]
fn the_layout_lists_each_node_and_its_tasks() {
    let node = |rank, first_task, tasks| StepNode {
        rank,
        first_task,
        tasks,
        cpus: 1,
    };
    let watched = Watched {
        layout: vec![node(0, 0, 2), node(1, 2, 2), node(2, 4, 1)],
        input: true,
        files: None,
    };
    assert_eq!(
        layout(&watched, &["rsl1", "rsl2", "rsl3"]),
        "Job step layout:\n\t5 tasks, 3 nodes (rsl[1-3])\n\n\
         \tNode 0 (rsl1), 2 task(s): 0 1 \n\
         \tNode 1 (rsl2), 2 task(s): 2 3 \n\
         \tNode 2 (rsl3), 1 task(s): 4 \n"
    );
}
