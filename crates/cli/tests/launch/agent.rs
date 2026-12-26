//! Agent mode: the scope a submission belongs to, `purr agent run`, and failures as objects.

use std::sync::Arc;
use std::time::{Duration, Instant};

use purr_core::ids::JobId;
use purr_core::job::{JobState, Reason, Tail};
use purr_core::msg::{ApiError, ErrorCode, JobEvent, Remedy, Reply, Request};
use purr_core::sched::Change;
use purr_core::spec::MemReq;
use purr_core::time::Time;
use purr_core::view::{Answer, JobsView, Query};
use purr_net::{ClientMsg, ServerMsg};

use crate::{Done, OK, Running, Site, exit_code, record};

const COMMIT: &str = "0123456789012345678901234567890123456789";

/// What a command of agent mode wrote: the line, nothing else, and the exit status.
fn line(done: &Done) -> &str {
    assert_eq!(done.err, "", "out {:?}", done.out);
    let line = done.out.strip_suffix('\n').unwrap();
    assert!(!line.contains('\n'), "{line}");
    line
}

fn a_submission_from_a_scope_belongs_there_and_says_so_in_json() {
    let site = Site::new();
    std::fs::create_dir(site.path().join(".git")).unwrap();
    std::fs::write(site.path().join(".git/HEAD"), format!("{COMMIT}\n")).unwrap();
    let args = ["--key=k", "--label", "n=1", "--label=n=2", "--wrap=true"];
    let mut command = site.command("sbatch", &args);
    command.env("PURR_SCOPE", "s/t").env("PURR_AGENT", "1");
    command.env("SLURM_JOB_ID", "7");
    let sbatch = Running::quiet(command);
    let mut ctl = site.controller();
    assert_eq!(ctl.entered(), ("s/t".to_owned(), Some(JobId(7))));
    // Nothing is to change before it is clear that the scope was entered.
    ctl.nothing_yet();
    ctl.send(&ServerMsg::Done(Ok(())));
    let (spec, _, env) = ctl.submitted(41);
    assert_eq!(spec.scope.as_deref(), Some("s/t"));
    assert_eq!(spec.key.as_deref(), Some("k"));
    let labels = [("n", "2"), ("commit", COMMIT)];
    assert_eq!(spec.labels, labels.map(|(n, v)| (n.into(), v.into())));
    assert!(!spec.tied, "only `agent run` is tied to who submits it");
    assert_eq!(spec.tail, 0);
    // What runs in the job is in the scope too, and reads what Slurm prints.
    assert!(env.contains(&"PURR_SCOPE=s/t".to_owned()), "{env:?}");
    assert!(!env.iter().any(|v| v.starts_with("PURR_AGENT=")), "{env:?}");
    let done = sbatch.finish();
    assert_eq!(done.code, 0);
    assert_eq!(line(&done), r#"{"schema":"purr/1","job":41}"#);
}

fn a_scope_named_on_the_command_line_is_inside_the_own_one() {
    let site = Site::new();
    let mut command = site.command("sbatch", &["--scope=u", "--throwaway", "--wrap=true"]);
    command.env("PURR_SCOPE", "s");
    let sbatch = Running::quiet(command);
    let mut ctl = site.controller();
    assert_eq!(ctl.entered(), ("s".to_owned(), None));
    ctl.send(&ServerMsg::Done(Ok(())));
    let (spec, _, env) = ctl.submitted(2);
    assert_eq!(spec.scope.as_deref(), Some("s/u"));
    assert!(spec.throwaway);
    assert!(spec.labels.is_empty(), "no commit outside agent mode");
    assert!(env.contains(&"PURR_SCOPE=s/u".to_owned()), "{env:?}");
    // Without agent mode the answer is Slurm's.
    let done = sbatch.finish();
    assert_eq!(done.out, "Submitted batch job 2\n");
}

fn a_refused_scope_stops_a_submission() {
    let site = Site::new();
    let mut command = site.command("sbatch", &["--wrap=true"]);
    command.env("PURR_SCOPE", "gone").env("PURR_AGENT", "1");
    let sbatch = Running::quiet(command);
    let mut ctl = site.controller();
    ctl.entered();
    let why = ApiError::new(
        ErrorCode::ScopeEnded,
        "scope gone is over: somebody ended it",
    );
    ctl.reply(Reply::Refused(why));
    let done = sbatch.finish();
    assert_eq!(done.code, 1);
    assert_eq!(
        line(&done),
        r#"{"schema":"purr/1","error":{"code":"SCOPE_ENDED","message":"The scope is over","detail":"scope gone is over: somebody ended it"}}"#
    );
}

fn agent_run_prints_one_object_and_ends_as_the_job() {
    let site = Site::new();
    let args = ["run", "-J", "t", "--", "printf", "a b", "it's"];
    let run = Running::quiet(site.command("agent", &args));
    let mut ctl = site.controller();
    let (spec, script, _) = ctl.submitted(5);
    assert!(spec.tied);
    assert_eq!(spec.tail, 8192);
    assert_eq!(spec.name, "t");
    let exec = "#!/bin/sh\nexec 'printf' 'a b' 'it'\\''s'\n";
    assert_eq!(script.unwrap(), exec);
    assert_eq!(spec.argv, ["printf", "a b", "it's"]);
    assert_eq!(spec.script_path, "");
    // The output goes aside, where git does not look.
    let stdout = spec.stdio.stdout.as_deref();
    assert_eq!(stdout, Some(".purr/slurm-%j.out"));
    let ignore = std::fs::read_to_string(site.path().join(".purr/.gitignore"));
    assert_eq!(ignore.unwrap(), "*\n");
    ctl.event(JobEvent::Waiting(Reason::Priority));
    let mut job = record(5, JobState::Failed, exit_code(3));
    (job.start, job.end) = (Some(Time(0)), Some(Time(2500)));
    job.tail = Some(Arc::new(Tail {
        text: b"boom\n".to_vec(),
        bytes: 5,
    }));
    ctl.event(JobEvent::Finished(job));
    ctl.names();
    let done = run.finish();
    assert_eq!(done.code, 3);
    let line = line(&done);
    assert!(
        line.starts_with(r#"{"schema":"purr/1","job":5,"name":"","state":"FAILED","#),
        "{line}"
    );
    let end = r#""elapsed_s":2.5,"exit":{"code":3,"signal":0},"output":{"file":"slurm-5.out","bytes":5,"tail":"boom\n"}}"#;
    assert!(line.ends_with(end), "{line}");
}

fn agent_run_writes_where_it_is_told_or_as_sbatch_if_it_cannot_make_room() {
    let site = Site::new();
    // Something else has the name.
    std::fs::write(site.path().join(".purr"), "").unwrap();
    for (args, expected) in [
        (&["run", "--", "true"][..], "slurm-%j.out"),
        (&["run", "-o", "my.log", "--", "true"][..], "my.log"),
    ] {
        let run = Running::quiet(site.command("agent", args));
        let mut ctl = site.controller();
        let (spec, ..) = ctl.submitted(1);
        assert_eq!(spec.stdio.stdout.as_deref(), Some(expected));
        ctl.event(JobEvent::Finished(record(1, JobState::Completed, OK)));
        ctl.names();
        assert_eq!(run.finish().code, 0);
    }
}

fn agent_run_goes_on_with_a_known_job_through_a_restart() {
    let site = Site::new();
    let run = Running::quiet(site.command("agent", &["run", "--key", "k", "--", "true"]));
    let mut ctl = site.controller();
    ctl.submission();
    ctl.reply(Reply::Submitted {
        job: JobId(9),
        tasks: 0,
        known: true,
    });
    assert!(matches!(ctl.request(), Request::Watch(JobId(9))));
    ctl.event(JobEvent::Waiting(Reason::Priority));
    drop(ctl);
    let mut ctl = site.controller();
    assert!(matches!(ctl.request(), Request::Watch(JobId(9))));
    ctl.event(JobEvent::Finished(record(9, JobState::Completed, OK)));
    ctl.names();
    let done = run.finish();
    assert_eq!(done.code, 0);
    assert!(line(&done).contains(r#""job":9,"#));
}

fn agent_run_says_what_was_refused_and_what_to_try() {
    let site = Site::new();
    let run = Running::quiet(site.command("agent", &["run", "--mem=99G", "--", "true"]));
    let mut ctl = site.controller();
    ctl.submission();
    let less = Remedy::Change(Change::Memory(MemReq::PerNode(48_000)));
    let why = ApiError::new(ErrorCode::Memory, "48000 MB at most").or(less);
    ctl.reply(Reply::Refused(why));
    let done = run.finish();
    assert_eq!(done.code, 1);
    assert_eq!(
        line(&done),
        r#"{"schema":"purr/1","error":{"code":"MEMORY","message":"Memory specification can not be satisfied","detail":"48000 MB at most","try":{"--mem":"48000M"}}}"#
    );
}

fn agent_run_gives_up_after_the_time_it_was_given() {
    let site = Site::new();
    let args = ["run", "--wait", "1s", "--", "sleep", "9"];
    let started = Instant::now();
    let run = Running::quiet(site.command("agent", &args));
    let mut ctl = site.controller();
    ctl.submitted(3);
    // Then it asks what the job was waiting for.
    let mut asked = site.controller();
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert!(matches!(asked.receive(), ClientMsg::Query(Query::Jobs(_))));
    let mut waits = record(3, JobState::Pending, OK);
    waits.note = Some("ReqNodeNotAvail, UnavailableNodes:n1".into());
    let view = JobsView {
        jobs: vec![Arc::new(*waits)],
        ..JobsView::default()
    };
    asked.send(&ServerMsg::Answer(Answer::Jobs(view)));
    let done = run.finish();
    assert_eq!(done.code, 1);
    let line = line(&done);
    let start = r#"{"schema":"purr/1","job":3,"error":{"code":"WAIT_TIMEOUT","#;
    assert!(line.starts_with(start), "{line}");
    let why = "it was still pending (ReqNodeNotAvail, UnavailableNodes:n1); a job of";
    assert!(line.contains(why), "{line}");
    // It hung up, which is what cancels the job.
    assert!(ctl.0.recv::<ClientMsg>().unwrap().is_none());
}

fn agent_run_gives_up_in_time_on_a_controller_that_is_stuck() {
    let site = Site::new();
    let args = ["run", "--wait", "1s", "--", "sleep", "9"];
    let started = Instant::now();
    let run = Running::quiet(site.command("agent", &args));
    let mut ctl = site.controller();
    ctl.submitted(3);
    // It takes the question what the job was waiting for, and says nothing.
    let _asked = site.controller();
    let done = run.finish();
    assert!(started.elapsed() < Duration::from_secs(4), "{}", done.out);
    assert_eq!(done.code, 1);
    let line = line(&done);
    let start = r#"{"schema":"purr/1","job":3,"error":{"code":"WAIT_TIMEOUT","#;
    assert!(line.starts_with(start), "{line}");
}

fn in_agent_mode_every_failure_is_one_object() {
    let site = Site::new();
    let agent = |args: &[&str]| {
        let mut command = site.command("sbatch", args);
        command.env("PURR_AGENT", "1");
        Running::quiet(command).finish()
    };
    let done = agent(&["--no-such-option"]);
    assert_eq!(done.code, 255);
    assert_eq!(
        line(&done),
        r#"{"schema":"purr/1","error":{"code":"INVALID","message":"unrecognized option '--no-such-option'"}}"#
    );
    std::fs::remove_file(site.path().join("ctl.sock")).unwrap();
    let done = agent(&["--wrap=true"]);
    assert_eq!(done.code, 1);
    let line = line(&done);
    assert!(
        line.starts_with(r#"{"schema":"purr/1","error":{"code":"UNREACHABLE","#),
        "{line}"
    );
    // Naming a format asks for Slurm's answer, errors included.
    let done = agent(&["--parsable", "--wrap=true"]);
    assert_eq!(done.out, "");
    assert!(
        done.err.contains("Unable to contact slurm controller"),
        "{}",
        done.err
    );
}

tests![
    a_submission_from_a_scope_belongs_there_and_says_so_in_json,
    a_scope_named_on_the_command_line_is_inside_the_own_one,
    a_refused_scope_stops_a_submission,
    agent_run_prints_one_object_and_ends_as_the_job,
    agent_run_writes_where_it_is_told_or_as_sbatch_if_it_cannot_make_room,
    agent_run_goes_on_with_a_known_job_through_a_restart,
    agent_run_says_what_was_refused_and_what_to_try,
    agent_run_gives_up_after_the_time_it_was_given,
    agent_run_gives_up_in_time_on_a_controller_that_is_stuck,
    in_agent_mode_every_failure_is_one_object,
];
