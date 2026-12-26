//! `salloc`: its command, the end of the job, and being interrupted while it waits.

use purr_core::ids::JobId;
use purr_core::job::{JobState, Reason};
use purr_core::msg::{JobEvent, Reply, Request};
use purr_core::spec::JobKind;
use rustix::process::Signal;

use crate::{HERE, OK, Running, Site, exit_code, record, run_info};

fn salloc_runs_a_command_and_gives_back() {
    let site = Site::new();
    let command = "echo job $SLURM_JOB_ID cpus $SLURM_CPUS_PER_TASK; exit 3";
    let salloc = Running::quiet(site.command("salloc", &["-c2", "sh", "-c", command]));
    let mut ctl = site.controller();
    let (spec, ..) = ctl.submitted(9);
    assert_eq!(
        (spec.kind, spec.name.as_str()),
        (JobKind::Alloc, "interactive")
    );
    ctl.event(JobEvent::Waiting(Reason::Resources));
    ctl.event(JobEvent::Started(run_info(9, &[HERE], 1)));
    assert_eq!(
        ctl.request(),
        Request::Relinquish {
            job: JobId(9),
            exit: exit_code(3),
        }
    );
    ctl.reply(Reply::Failed(Vec::new()));
    ctl.event(JobEvent::Finished(record(
        9,
        JobState::Failed,
        exit_code(3),
    )));
    let done = salloc.finish();
    assert_eq!((done.code, done.out.as_str()), (3, "job 9 cpus 2\n"));
    assert_eq!(
        done.err,
        "salloc: Pending job allocation 9\nsalloc: job 9 queued and waiting for resources\n\
         salloc: job 9 has been allocated resources\nsalloc: Granted job allocation 9\n\
         salloc: Nodes n1 are ready for job\nsalloc: Relinquishing job allocation 9\n"
    );
}

fn salloc_counts_a_killed_command_as_done() {
    for (signal, code) in [("KILL", 0), ("SEGV", 1)] {
        let site = Site::new();
        let command = format!("kill -{signal} $$");
        let salloc = Running::quiet(site.command("salloc", &["sh", "-c", &command]));
        let mut ctl = site.controller();
        ctl.submitted(9);
        ctl.event(JobEvent::Started(run_info(9, &[HERE], 1)));
        ctl.request();
        ctl.reply(Reply::Failed(Vec::new()));
        ctl.event(JobEvent::Finished(record(9, JobState::Cancelled, OK)));
        assert_eq!(salloc.finish().code, code);
    }
}

fn salloc_hears_that_its_job_was_revoked() {
    let site = Site::new();
    let salloc = Running::quiet(site.command("salloc", &["-K", "sleep", "30"]));
    let mut ctl = site.controller();
    ctl.submitted(9);
    ctl.event(JobEvent::Started(run_info(9, &[HERE], 1)));
    salloc.shows(true, "ready for job");
    ctl.event(JobEvent::Finished(record(9, JobState::Cancelled, OK)));
    let done = salloc.finish();
    // Without a terminal -K sends SIGTERM, which counts as a failure of the command.
    assert_eq!(done.code, 1, "{}", done.err);
    assert!(
        done.err
            .ends_with("salloc: Job allocation 9 has been revoked.\n")
    );
}

fn salloc_withdraws_when_interrupted_while_waiting() {
    let site = Site::new();
    let salloc = Running::quiet(site.command("salloc", &["true"]));
    let mut ctl = site.controller();
    ctl.submitted(9);
    ctl.event(JobEvent::Waiting(Reason::Resources));
    salloc.shows(true, "queued");
    salloc.signal(Signal::INT);
    assert!(matches!(ctl.request(), Request::Cancel { .. }));
    ctl.reply(Reply::Failed(Vec::new()));
    let done = salloc.finish();
    assert_eq!(done.code, 1);
    let said = "salloc: Job aborted due to signal\nsalloc: Job allocation 9 has been revoked.\n";
    assert!(done.err.ends_with(said), "{}", done.err);
}

tests![
    salloc_runs_a_command_and_gives_back,
    salloc_counts_a_killed_command_as_done,
    salloc_hears_that_its_job_was_revoked,
    salloc_withdraws_when_interrupted_while_waiting,
];
