//! `srun` with a job of its own: how it goes and how it fails, waiting and giving up, and
//! signals.

use std::thread;
use std::time::Duration;

use purr_core::ids::JobId;
use purr_core::job::{JobState, NodeEnd, Reason};
use purr_core::msg::{ApiError, ErrorCode, JobEvent, JobSel, Reply, Request, SignalScope};
use purr_core::spec::{JobKind, MemReq};
use purr_core::step::{FromStep, Knock, ToStep};
use purr_core::time::Span;
use rustix::process::Signal;

use crate::{HERE, OK, Running, Site, exit_code, killed, record, run_info, started, write_fd};

fn srun_runs_a_job_of_its_own() {
    let site = Site::new();
    let args = [
        "--partition=main",
        "--ntasks=1",
        "-c2",
        "--mem=1G",
        "--time=00:05:00",
    ];
    let args = [
        &args[..],
        &["--job-name=t", "--kill-on-bad-exit=1", "--", "echo", "x"],
    ]
    .concat();
    let srun = Running::quiet(site.command("srun", &args));
    let mut ctl = site.controller();
    let (spec, script, env) = ctl.submitted(7);
    assert_eq!((spec.kind, spec.name.as_str()), (JobKind::Run, "t"));
    assert_eq!(spec.argv, ["echo", "x"]);
    assert_eq!(script, None);
    assert!(spec.tasks.kill_on_bad_exit);
    assert_eq!(spec.res.mem, Some(MemReq::PerNode(1024)));
    assert_eq!(spec.limit, Some(Span::from_mins(5)));
    assert!(env.contains(&"SLURM_CPUS_PER_TASK=2".to_owned()), "{env:?}");
    ctl.event(JobEvent::Started(run_info(7, &[HERE], 1)));
    let mut node = site.node();
    let (knock, fds) = node.knock();
    assert!(matches!(knock, Knock::Attach(run) if run.job == JobId(7)));
    assert_eq!(fds.len(), 3);
    write_fd(&fds[1], b"x\n");
    write_fd(&fds[2], b"warn\n");
    drop(fds);
    node.send(&FromStep::Started);
    node.task(0, OK);
    node.ended(OK, NodeEnd::Ended);
    // Without the controller's record srun keeps waiting.
    thread::sleep(Duration::from_millis(50));
    ctl.event(JobEvent::Finished(record(7, JobState::Completed, OK)));
    let done = srun.finish();
    assert_eq!(
        (done.code, done.out.as_str(), done.err.as_str()),
        (0, "x\n", "warn\n")
    );
}

fn srun_reports_how_tasks_failed() {
    let cases = [
        (exit_code(3), NodeEnd::Ended, 3, "Exited with exit code 3"),
        (killed(15), NodeEnd::Ended, 143, "Terminated"),
        (killed(9), NodeEnd::Ended, 137, "Killed"),
        (killed(9), NodeEnd::OutOfMemory, 1, "Out Of Memory"),
        (killed(11), NodeEnd::Ended, 139, "Segmentation fault"),
    ];
    for (exit, end, code, said) in cases {
        let site = Site::new();
        let srun = Running::quiet(site.command("srun", &["false"]));
        let mut ctl = site.controller();
        let mut node = started(&site, &mut ctl);
        node.task(0, exit);
        node.ended(exit, end);
        let state = match end {
            NodeEnd::OutOfMemory => JobState::OutOfMemory,
            _ => JobState::Failed,
        };
        ctl.event(JobEvent::Finished(record(8, state, exit)));
        let done = srun.finish();
        assert_eq!(done.code, code, "{}", done.err);
        assert_eq!(done.err, format!("srun: error: n1: task 0: {said}\n"));
    }
}

fn srun_says_when_it_waits_and_gets_revoked() {
    let site = Site::new();
    let srun = Running::quiet(site.command("srun", &["true"]));
    let mut ctl = site.controller();
    ctl.submitted(8);
    ctl.event(JobEvent::Waiting(Reason::Resources));
    srun.shows(true, "srun: job 8 queued and waiting for resources\n");
    ctl.event(JobEvent::Finished(record(8, JobState::Cancelled, OK)));
    let done = srun.finish();
    assert_eq!(done.code, 1);
    assert_eq!(
        done.err,
        "srun: job 8 queued and waiting for resources\nsrun: Job has been cancelled\n\
         srun: error: Unable to allocate resources: Job/step already completing or completed\n"
    );
}

fn jobs_are_told_that_their_nodes_are_out_of_service() {
    let over = "Job/step already completing or completed\n";
    let away = "Required node not available (down, drained or reserved)\n";
    for (command, quiet) in [
        ("srun", false),
        ("srun", true),
        ("salloc", false),
        ("salloc", true),
    ] {
        let site = Site::new();
        let words: &[&str] = if quiet { &["-Q", "true"] } else { &["true"] };
        let waits = Running::quiet(site.command(command, words));
        let mut ctl = site.controller();
        ctl.submitted(8);
        ctl.event(JobEvent::Waiting(Reason::ReqNodeNotAvail));
        if !quiet {
            waits.shows(true, "queued and waiting for resources\n");
        }
        ctl.event(JobEvent::Finished(record(8, JobState::Cancelled, OK)));
        let done = waits.finish();
        assert_eq!(done.code, 1);
        let said = match (command, quiet) {
            ("srun", false) => format!(
                "srun: {away}srun: job 8 queued and waiting for resources\n\
                 srun: Job has been cancelled\n\
                 srun: error: Unable to allocate resources: {over}"
            ),
            ("srun", true) => format!("srun: error: Unable to allocate resources: {over}"),
            (_, false) => format!(
                "salloc: {away}salloc: Pending job allocation 8\n\
                 salloc: job 8 queued and waiting for resources\n\
                 salloc: Job has been cancelled\n\
                 salloc: Job allocation 8 has been revoked.\n\
                 salloc: error: Job submit/allocate failed: {over}"
            ),
            (_, true) => format!("salloc: error: Job submit/allocate failed: {over}"),
        };
        assert_eq!(done.err, said);
    }
}

fn srun_gives_up_at_once_with_immediate() {
    let busy = "Requested nodes are busy";
    let away = "Required node not available (down, drained or reserved)";
    let tried = [
        ("srun", "Unable to allocate resources"),
        ("salloc", "Job submit/allocate failed"),
    ];
    for (command, tried) in tried {
        for (reason, why) in [(Reason::Resources, busy), (Reason::ReqNodeNotAvail, away)] {
            let site = Site::new();
            let asks = Running::quiet(site.command(command, &["-I", "true"]));
            let mut ctl = site.controller();
            ctl.submitted(8);
            ctl.event(JobEvent::Waiting(reason));
            assert!(matches!(ctl.request(), Request::Cancel { .. }));
            ctl.reply(Reply::Failed(Vec::new()));
            let done = asks.finish();
            let said = format!("{command}: error: {tried}: {why}\n");
            assert_eq!((done.code, done.err), (1, said));
        }
    }
}

fn ctrl_c_while_queued_cancels_the_job() {
    let site = Site::new();
    let srun = Running::quiet(site.command("srun", &["true"]));
    let mut ctl = site.controller();
    ctl.submitted(8);
    ctl.event(JobEvent::Waiting(Reason::Resources));
    srun.shows(true, "queued");
    srun.signal(Signal::INT);
    assert_eq!(
        ctl.request(),
        Request::Cancel {
            jobs: vec![JobSel::job(JobId(8))],
            signal: None,
            scope: SignalScope::Full,
        }
    );
    ctl.reply(Reply::Failed(Vec::new()));
    let done = srun.finish();
    assert_eq!(done.code, 1);
    assert!(
        done.err
            .ends_with("srun: Job allocation 8 has been revoked\n")
    );
}

fn an_ignored_interrupt_stays_ignored() {
    let site = Site::new();
    // As a shell starts a job in the background of a script.
    let srun = Running::quiet(site.shell("trap '' INT; exec \"$0\" \"$@\"", "srun", &["true"]));
    let mut ctl = site.controller();
    let mut node = started(&site, &mut ctl);
    thread::sleep(Duration::from_millis(50));
    srun.signal(Signal::INT);
    thread::sleep(Duration::from_millis(50));
    node.ended(OK, NodeEnd::Ended);
    ctl.event(JobEvent::Finished(record(8, JobState::Completed, OK)));
    let done = srun.finish();
    assert_eq!((done.code, done.err.as_str()), (0, ""));
}

fn signals_reach_the_tasks() {
    let site = Site::new();
    let srun = Running::quiet(site.command("srun", &["sleep", "9"]));
    let mut ctl = site.controller();
    let mut node = started(&site, &mut ctl);
    thread::sleep(Duration::from_millis(50));
    srun.signal(Signal::USR1);
    assert_eq!(node.receive::<ToStep>(), ToStep::Signal(10));
    srun.signal(Signal::INT);
    srun.shows(true, "srun: interrupt (one more within 1 sec to abort)\n");
    srun.shows(true, "srun: StepId=8.0 task 0: running\n");
    srun.signal(Signal::INT);
    assert_eq!(node.receive::<ToStep>(), ToStep::Signal(2));
    node.task(0, killed(2));
    node.ended(killed(2), NodeEnd::Ended);
    ctl.event(JobEvent::Finished(record(
        8,
        JobState::Cancelled,
        killed(2),
    )));
    let done = srun.finish();
    assert_eq!(done.code, 130, "{}", done.err);
    assert!(
        done.err.contains("srun: sending Ctrl-C to StepId=8.0\n"),
        "{}",
        done.err
    );
    assert!(
        !done.err.contains("Interrupt"),
        "srun ended it itself: {}",
        done.err
    );
}

fn srun_reports_a_failed_node() {
    let site = Site::new();
    let srun = Running::quiet(site.command("srun", &["true"]));
    let mut ctl = site.controller();
    let node = started(&site, &mut ctl);
    drop(node);
    ctl.event(JobEvent::Finished(record(
        8,
        JobState::NodeFail,
        exit_code(1),
    )));
    let done = srun.finish();
    assert_eq!(done.code, 1);
    assert_eq!(done.err, "srun: error: Node failure on n1\n");
}

fn srun_reports_a_refused_job() {
    let site = Site::new();
    let srun = Running::quiet(site.command("srun", &["--gpus=9", "true"]));
    let mut ctl = site.controller();
    ctl.submission();
    ctl.reply(Reply::Refused(ApiError::from(ErrorCode::NodeConfig)));
    let done = srun.finish();
    let said = "srun: error: Unable to allocate resources: Requested node configuration is not \
                available\n";
    assert_eq!((done.code, done.err.as_str()), (1, said));
}

tests![
    srun_runs_a_job_of_its_own,
    srun_reports_how_tasks_failed,
    srun_says_when_it_waits_and_gets_revoked,
    jobs_are_told_that_their_nodes_are_out_of_service,
    srun_gives_up_at_once_with_immediate,
    ctrl_c_while_queued_cancels_the_job,
    an_ignored_interrupt_stays_ignored,
    signals_reach_the_tasks,
    srun_reports_a_failed_node,
    srun_reports_a_refused_job,
];
