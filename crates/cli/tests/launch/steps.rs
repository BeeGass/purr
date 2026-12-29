//! `srun` as a step of a job: what it inherits, how it finds its node, and jobs that are over.

use std::io::Write;
use std::process::Stdio;
use std::thread;
use std::time::Duration;

use purr_core::ids::JobId;
use purr_core::job::{JobState, NodeEnd};
use purr_core::msg::{ApiError, ErrorCode, JobEvent, Reply, Request};
use purr_core::spec::MemReq;
use purr_core::step::{FromStep, Knock, StepNode, ToStep};

use crate::{
    AWAY, HERE, OK, Running, Site, grant, record, run_info, started, step_command, tunnel,
};

fn a_step_inherits_from_its_job() {
    let site = Site::new();
    let mut command = step_command(&site, &["--gpus=1", "hostname"]);
    command
        .env("SLURM_NTASKS", "3")
        .env("SLURM_MEM_PER_NODE", "512")
        .env("SLURM_CPUS_PER_TASK", "2")
        .env("SLURM_JOB_NAME", "outer")
        .env("SLURM_GPUS", "2");
    let srun = Running::quiet(command);
    let mut node = site.node();
    let (Knock::Step(request), fds) = node.knock() else {
        panic!("expected a step");
    };
    assert_eq!((request.job, fds.len()), (JobId(5), 3));
    assert_eq!(request.spec.name, "hostname");
    assert_eq!(request.spec.argv, ["hostname"]);
    assert_eq!(request.spec.ntasks, Some(3));
    assert_eq!(request.spec.cpus_per_task, Some(2));
    assert_eq!(request.spec.mem, Some(MemReq::PerNode(512)));
    let gpus = request.spec.gres.unwrap();
    assert_eq!((gpus.len(), gpus[0].count), (1, 1), "the typed one wins");
    drop(fds);
    grant(&mut node, 0, 3);
    for task in 0..3 {
        node.task(task, OK);
    }
    node.ended(OK, NodeEnd::Ended);
    let done = srun.finish();
    assert_eq!((done.code, done.err.as_str()), (0, ""));
}

fn a_step_explicitly_without_gres_keeps_only_inherited_cpus() {
    let site = Site::new();
    let mut command = step_command(&site, &["--gres=none", "true"]);
    command
        .env("SLURM_GPUS", "2")
        .env("SLURM_CPUS_PER_GPU", "3")
        .env("SLURM_NTASKS_PER_GPU", "2")
        .env("SLURM_TRES_PER_TASK", "cpu=1,gres/gpu=2")
        .env("SLURM_TRES_BIND", "gres/gpu:single:2");
    let child = Running::quiet(command);
    let mut node = site.node();
    let (Knock::Step(request), fds) = node.knock() else {
        panic!("expected a step");
    };
    drop(fds);
    assert_eq!(request.spec.gres, Some(Vec::new()));
    assert_eq!(request.spec.cpus_per_task, Some(1));
    let env = String::from_utf8_lossy(&request.spec.env);
    assert!(
        !env.contains("SLURM_TRES_BIND=") && !env.contains("SLURM_CPUS_PER_GPU="),
        "{env}"
    );
    grant(&mut node, 0, 1);
    node.ended(OK, NodeEnd::Ended);
    assert_eq!(child.finish().code, 0);
}

/// The CPUs per task of the step that `srun` asks for.
fn step_cpus(args: &[&str]) -> Option<u32> {
    let site = Site::new();
    let srun = Running::quiet(step_command(&site, args));
    let mut node = site.node();
    let (Knock::Step(request), fds) = node.knock() else {
        panic!("expected a step");
    };
    drop(fds);
    grant(&mut node, 0, 1);
    node.ended(OK, NodeEnd::Ended);
    let done = srun.finish();
    assert_eq!((done.code, done.err.as_str()), (0, ""));
    request.spec.cpus_per_task
}

fn exact_means_one_cpu_per_task_unless_more_are_named() {
    assert_eq!(step_cpus(&["true"]), None);
    assert_eq!(step_cpus(&["--exact", "true"]), Some(1));
    assert_eq!(step_cpus(&["--exact", "-c3", "true"]), Some(3));
}

fn a_step_waits_for_resources_and_says_so() {
    let site = Site::new();
    let srun = Running::quiet(step_command(&site, &["true"]));
    let mut node = site.node();
    let (_, fds) = node.knock();
    drop(fds);
    node.send(&FromStep::Waiting);
    srun.shows(
        true,
        "step creation temporarily disabled, retrying (Requested nodes are busy)",
    );
    grant(&mut node, 3, 1);
    node.task(0, OK);
    node.ended(OK, NodeEnd::Ended);
    let done = srun.finish();
    assert_eq!(done.code, 0);
    assert!(
        done.err.ends_with("srun: Step created for StepId=5.3\n"),
        "{}",
        done.err
    );
}

fn a_step_of_a_job_elsewhere_goes_to_its_node() {
    let site = Site::new();
    let mut command = site.command("srun", &["--jobid=5", "--overlap", "bash"]);
    command.stdin(Stdio::piped());
    let mut srun = Running::start(command);
    let mut input = srun.child.stdin.take().unwrap();
    let mut node = site.node();
    let (knock, fds) = node.knock();
    assert!(matches!(knock, Knock::Step(ref r) if r.spec.overlap));
    drop(fds);
    node.send(&FromStep::Refused("no such job here".into()));
    let mut ctl = site.controller();
    assert_eq!(ctl.request(), Request::Watch(JobId(5)));
    ctl.event(JobEvent::Started(run_info(5, &[AWAY], 1)));
    let mut node = tunnel(&site.ctl, "n2");
    let (knock, fds) = node.knock();
    assert!(matches!(knock, Knock::Step(_)), "{knock:?}");
    assert!(fds.is_empty());
    node.send(&FromStep::Granted {
        info: run_info(5, &[AWAY], 1),
        step: 1,
        layout: vec![StepNode {
            rank: 0,
            first_task: 0,
            tasks: 1,
            cpus: 1,
        }],
    });
    input.write_all(b"ls\n").unwrap();
    assert_eq!(node.receive::<ToStep>(), ToStep::Stdin(b"ls\n".to_vec()));
    drop(input);
    assert_eq!(node.receive::<ToStep>(), ToStep::StdinEnd);
    node.output(0, b"files\n");
    node.task(0, OK);
    node.ended(OK, NodeEnd::Ended);
    let done = srun.finish();
    assert_eq!((done.code, done.out.as_str()), (0, "files\n"));
}

fn a_step_of_a_job_that_is_gone_says_so() {
    let site = Site::new();
    let srun = Running::quiet(site.command("srun", &["--jobid=99", "true"]));
    let mut node = site.node();
    let (_, fds) = node.knock();
    drop(fds);
    node.send(&FromStep::Refused("unknown".into()));
    let mut ctl = site.controller();
    ctl.request();
    ctl.reply(Reply::Refused(ApiError::from(ErrorCode::InvalidJobId)));
    let done = srun.finish();
    assert_eq!(done.code, 1);
    assert_eq!(
        done.err,
        "srun: error: Unable to confirm allocation for job 99: Invalid job id specified\n\
         srun: Check SLURM_JOB_ID environment variable. Expired or invalid job 99\n"
    );
}

fn a_refused_step_on_this_node_is_reported() {
    let site = Site::new();
    let srun = Running::quiet(step_command(&site, &["--mem=99G", "true"]));
    let mut node = site.node();
    let (_, fds) = node.knock();
    drop(fds);
    node.send(&FromStep::Refused(
        "Memory required by task is not available".into(),
    ));
    let mut ctl = site.controller();
    ctl.request();
    ctl.event(JobEvent::Started(run_info(5, &[HERE], 1)));
    let done = srun.finish();
    let said = "srun: error: Unable to create step for job 5: Memory required by task is not \
                available\n";
    assert_eq!((done.code, done.err.as_str()), (1, said));
    site.nobody_else_knocks();
}

/// What a node answers when the job or step is over there.
fn over() -> FromStep {
    FromStep::Refused(ErrorCode::AlreadyDone.text().into())
}

fn a_node_where_the_job_is_over_is_no_launch_failure() {
    let site = Site::new();
    let srun = Running::quiet(site.command("srun", &["-N2", "true"]));
    let mut ctl = site.controller();
    ctl.submitted(8);
    ctl.event(JobEvent::Started(run_info(8, &[HERE, AWAY], 1)));
    let mut here = site.node();
    let (_, fds) = here.knock();
    drop(fds);
    let mut away = tunnel(&site.ctl, "n2");
    let (knock, _) = away.knock();
    assert!(matches!(knock, Knock::Attach(_)), "{knock:?}");
    // The refusal comes before the other node has said anything.
    away.send(&over());
    thread::sleep(Duration::from_millis(100));
    here.task(0, OK);
    here.ended(OK, NodeEnd::Ended);
    ctl.event(JobEvent::Finished(record(8, JobState::Completed, OK)));
    let done = srun.finish();
    assert_eq!((done.code, done.err.as_str()), (0, ""));
}

fn a_job_over_before_any_task_ran_is_a_launch_failure() {
    let site = Site::new();
    let srun = Running::quiet(site.command("srun", &["true"]));
    let mut ctl = site.controller();
    let mut node = started(&site, &mut ctl);
    node.send(&over());
    ctl.event(JobEvent::Finished(record(8, JobState::Cancelled, OK)));
    let done = srun.finish();
    let said = "srun: error: Application launch failed: Job/step already completing or \
                completed\n";
    assert_eq!((done.code, done.err.as_str()), (1, said));
}

fn a_step_node_where_it_is_over_is_no_failure() {
    let site = Site::new();
    let mut command = site.command("srun", &["-N2", "true"]);
    command.env("SLURM_JOB_ID", "5");
    let srun = Running::quiet(command);
    let mut first = site.node();
    let (_, fds) = first.knock();
    drop(fds);
    let share = |rank| StepNode {
        rank,
        first_task: rank,
        tasks: 1,
        cpus: 1,
    };
    first.send(&FromStep::Granted {
        info: run_info(5, &[HERE, AWAY], 1),
        step: 0,
        layout: vec![share(0), share(1)],
    });
    let mut second = tunnel(&site.ctl, "n2");
    let (knock, _) = second.knock();
    assert!(matches!(knock, Knock::Join(_)), "{knock:?}");
    second.send(&over());
    thread::sleep(Duration::from_millis(100));
    first.task(0, OK);
    first.ended(OK, NodeEnd::Ended);
    let done = srun.finish();
    assert_eq!((done.code, done.err.as_str()), (0, ""));
}

fn a_step_of_a_job_without_this_node_is_not_offered_here() {
    let site = Site::new();
    let mut command = step_command(&site, &["true"]);
    command.env("SLURM_JOB_NODELIST", "n[2-3]");
    let srun = Running::quiet(command);
    let mut ctl = site.controller();
    assert_eq!(ctl.request(), Request::Watch(JobId(5)));
    ctl.event(JobEvent::Started(run_info(5, &[AWAY], 1)));
    let mut node = tunnel(&site.ctl, "n2");
    let (knock, _) = node.knock();
    assert!(matches!(knock, Knock::Step(_)), "{knock:?}");
    grant(&mut node, 0, 1);
    node.ended(OK, NodeEnd::Ended);
    let done = srun.finish();
    assert_eq!(done.code, 0, "{}", done.err);
    // The daemon here was never asked.
    site.nobody_else_knocks();
}

tests![
    a_step_inherits_from_its_job,
    a_step_explicitly_without_gres_keeps_only_inherited_cpus,
    exact_means_one_cpu_per_task_unless_more_are_named,
    a_node_where_the_job_is_over_is_no_launch_failure,
    a_job_over_before_any_task_ran_is_a_launch_failure,
    a_step_node_where_it_is_over_is_no_failure,
    a_step_of_a_job_without_this_node_is_not_offered_here,
    a_step_waits_for_resources_and_says_so,
    a_step_of_a_job_elsewhere_goes_to_its_node,
    a_step_of_a_job_that_is_gone_says_so,
    a_refused_step_on_this_node_is_reported,
];
