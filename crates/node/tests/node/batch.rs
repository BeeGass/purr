//! Batch scripts: how they run, where their output goes, how they are ended and what is
//! reported.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use purr_core::job::{EndCause, Exit, JobState, NodeEnd, StepId};
use purr_core::msg::{CtlMsg, SignalScope};
use purr_core::spec::WarnSignal;
use purr_core::time::Span;

use crate::fixture::{Ctl, Job, MARK, alive, core_cpus, line_of, read, stat, wait_until};

tests!(
    a_batch_job_runs_is_reported_and_forgotten,
    exit_status_and_signals_are_told_apart,
    output_goes_where_the_patterns_say,
    a_missing_working_directory_is_replaced_by_tmp,
    a_job_that_cannot_start_fails_with_the_reason,
    cancelling_ends_every_process_and_says_why,
    what_ignores_sigterm_is_killed_after_the_grace_time,
    the_time_limit_ends_the_job,
    a_frozen_job_uses_no_time_and_a_new_limit_counts,
    a_suspended_job_is_killed_outright,
    the_warning_signal_arrives_before_the_limit,
    signals_reach_the_script_or_the_steps,
    what_a_script_leaves_behind_is_killed,
    the_end_of_the_output_goes_into_the_report_if_asked_for,
    what_is_written_while_the_job_is_ended_is_in_the_tail,
    the_report_refuses_a_symlinked_temp_file,
);

fn the_report_refuses_a_symlinked_temp_file() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let script = "#!/bin/sh\necho > ready\nwhile [ ! -e go ]; do sleep 0.01; done\n";
    let job = Job::batch(&node, script);
    let run = job.launch(&mut node);
    line_of(&job.work().join("ready"));
    // `spool::create` enforces `O_NOFOLLOW`, so a planted symlink at
    // `report.tmp` must be refused instead of following `/dev/full`.
    // Disk-full retries are covered deterministically by
    // `shepherd::end::tests::write_report_waits_for_space_and_retries_io_failures_before_notifying`.
    let partial = node.spool(run).join("report.tmp");
    std::os::unix::fs::symlink("/dev/full", &partial).unwrap();
    std::fs::write(job.work().join("go"), "").unwrap();
    let report = node.report_unconfirmed(run);
    assert_eq!(report.end, NodeEnd::Lost);
    assert!(!node.spool(run).join("report").exists());
    assert_eq!(
        std::fs::read_link(&partial).unwrap(),
        Path::new("/dev/full")
    );
    std::fs::remove_file(&partial).unwrap();
    node.send(&CtlMsg::Confirm(run));
}

fn the_end_of_the_output_goes_into_the_report_if_asked_for() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    // A thousand lines of six bytes: a window of twenty begins in the middle of one.
    let script = "#!/bin/sh\nfor i in $(seq 10000 10999); do echo $i; done\necho err >&2\n";
    let mut job = Job::batch(&node, script);
    job.spec().tail = 20;
    job.spec().stdio.stderr = Some("err".into());
    let run = job.launch(&mut node);
    let tail = node.report(run).tail.expect("a tail");
    assert_eq!(
        (String::from_utf8(tail.text).unwrap().as_str(), tail.bytes),
        ("10997\n10998\n10999\n", 6000),
        "of standard output alone"
    );

    let job = Job::batch(&node, "#!/bin/sh\necho said\n");
    let run = job.launch(&mut node);
    assert_eq!(node.report(run).tail, None, "not asked for");

    // What is not a regular file has no end.
    let mut job = Job::batch(&node, "#!/bin/sh\necho said\n");
    job.spec().tail = 20;
    job.spec().stdio.stdout = Some("/dev/null".into());
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!((report.end, report.tail), (NodeEnd::Ended, None));
}

fn what_is_written_while_the_job_is_ended_is_in_the_tail() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let script = "#!/bin/sh\n\
        trap 'sleep 0.2; echo last words; exit 0' TERM\n\
        echo > ready\n\
        sleep 30 &\n\
        wait\n";
    let mut job = Job::batch(&node, script);
    job.spec().tail = 4096;
    let run = job.launch(&mut node);
    line_of(&job.work().join("ready"));
    node.send(&CtlMsg::End {
        run,
        cause: EndCause::Cancelled(0),
    });
    let tail = node.report(run).tail.expect("a tail");
    let out = read(&job.out());
    assert_eq!(String::from_utf8(tail.text).unwrap(), out, "all of it");
    assert_eq!(tail.bytes, out.len() as u64);
    assert!(
        out.contains("CANCELLED AT ") && out.ends_with("last words\n"),
        "{out}"
    );

    // What outlives the script and goes on writing is killed before the end is read.
    let script = "#!/bin/sh\n(while :; do echo tick; sleep 0.001; done) &\nsleep 0.1\n";
    let mut job = Job::batch(&node, script);
    job.spec().tail = 8;
    let run = job.launch(&mut node);
    let tail = node.report(run).tail.expect("a tail");
    assert_eq!(tail.bytes, read(&job.out()).len() as u64);
}

fn environment(text: &str) -> BTreeMap<&str, &str> {
    text.lines().filter_map(|l| l.split_once('=')).collect()
}

fn a_batch_job_runs_is_reported_and_forgotten() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let mut job = Job::batch(
        &node,
        "#!/bin/sh\n\
         echo out $SLURM_JOB_ID $SLURM_JOB_NAME $MARK \"$@\"\n\
         echo err >&2\n\
         env > env\n\
         echo $$ $SLURM_TASK_PID\n\
         umask\n\
         pwd\n",
    );
    job.spec().argv = vec!["a b".into(), "c".into()];
    job.env.extend_from_slice(
        b"SLURM_STEP_ID=7\0SLURM_ARRAY_TASK_ID=3\0SLURM_UMASK=0000\0SLURM_SUBMIT_DIR=/from/here\0",
    );
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(
        (report.end, report.exit),
        (NodeEnd::Ended, Exit::default()),
        "{report:?}"
    );
    let [step] = &report.steps[..] else {
        panic!("{report:?}")
    };
    assert_eq!(
        (step.id, step.state, step.tasks, step.cpus),
        (StepId::Batch, JobState::Completed, 1, core_cpus(&node))
    );
    assert!(step.usage.max_rss_kb > 0, "{step:?}");
    let out = read(&job.out());
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines[0], format!("out {} t {MARK} a b c", run.job));
    assert_eq!(lines[1], "err", "standard error shares the file");
    let pids: Vec<&str> = lines[2].split(' ').collect();
    assert_eq!(pids[0], pids[1]);
    assert_eq!(lines[3], "0022");
    assert_eq!(lines[4], job.info.spec.cwd);
    let text = read(&job.work().join("env"));
    let env = environment(&text);
    for (name, value) in [
        ("SLURM_JOB_ID", run.job.to_string()),
        ("SLURM_SUBMIT_DIR", "/from/here".to_owned()),
        ("SLURMD_NODENAME", "n1".to_owned()),
        ("HOSTNAME", "n1".to_owned()),
        ("SLURM_NNODES", "1".to_owned()),
        ("SLURM_PROCID", "0".to_owned()),
        ("SLURM_MEM_PER_NODE", "200".to_owned()),
        ("SLURM_CPUS_ON_NODE", core_cpus(&node).to_string()),
        ("ENVIRONMENT", "BATCH".to_owned()),
        ("TMPDIR", "/tmp".to_owned()),
        ("MARK", MARK.to_owned()),
        ("PURR_RUN_DIR", node.run_dir().display().to_string()),
    ] {
        assert_eq!(env.get(name), Some(&value.as_str()), "{name}");
    }
    for stale in [
        "SLURM_STEP_ID",
        "SLURM_ARRAY_TASK_ID",
        "SLURM_UMASK",
        "SLURM_NTASKS",
    ] {
        assert!(!env.contains_key(stale), "{stale}");
    }
    wait_until("the run to be forgotten", || !node.spool(run).exists());
}

fn exit_status_and_signals_are_told_apart() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let status = Job::batch(&node, "#!/bin/sh\nexit 3\n");
    let signal = Job::batch(&node, "#!/bin/sh\nkill -KILL $$\n");
    let large = Job::batch(&node, "#!/bin/sh\nexit 141\n");
    for (job, exit) in [
        (status, Exit { code: 3, signal: 0 }),
        (signal, Exit { code: 0, signal: 9 }),
        (
            large,
            Exit {
                code: 141,
                signal: 0,
            },
        ),
    ] {
        let run = job.launch(&mut node);
        let report = node.report(run);
        assert_eq!((report.exit, report.end), (exit, NodeEnd::Ended));
        assert_eq!(report.steps[0].state, JobState::Failed);
    }
}

fn output_goes_where_the_patterns_say() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let mut job = Job::batch(&node, "#!/bin/sh\necho out\necho err >&2\n");
    job.spec().stdio.stdout = Some("logs/%x-%j.out".into());
    job.spec().stdio.stderr = Some("logs/deeper/%4j.err".into());
    let run = job.launch(&mut node);
    node.report(run);
    let logs = job.work().join("logs");
    assert_eq!(read(&logs.join(format!("t-{}.out", run.job))), "out\n");
    let err = logs.join(format!("deeper/{:04}.err", run.job.0));
    assert_eq!(read(&err), "err\n");

    // The default is to start the file afresh; append keeps what is there.
    let file = job.work().join("same");
    std::fs::write(&file, "before\n").unwrap();
    for (append, want) in [(Some(true), "before\nx\n"), (None, "x\n")] {
        let mut job = Job::batch(&node, "#!/bin/sh\necho x\n");
        job.spec().stdio.stdout = Some(file.display().to_string());
        job.spec().stdio.append = append;
        let run = job.launch(&mut node);
        node.report(run);
        assert_eq!(read(&file), want, "{append:?}");
    }
}

fn a_missing_working_directory_is_replaced_by_tmp() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let mut job = Job::batch(&node, "#!/bin/sh\npwd\n");
    let missing = job.work().join("absent");
    let out = job.work().join("out");
    job.spec().cwd = missing.display().to_string();
    job.spec().stdio.stdout = Some(out.display().to_string());
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(report.exit, Exit::default());
    let want = format!(
        "slurmstepd: error: couldn't chdir to `{}': No such file or directory: going to /tmp instead\n/tmp\n",
        missing.display()
    );
    assert_eq!(read(&out), want);
}

fn a_job_that_cannot_start_fails_with_the_reason() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let mut job = Job::batch(&node, "#!/bin/sh\necho never\n");
    job.spec().stdio.stdout = Some("/proc/nope/out".into());
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::BadJob, "{report:?}");
    assert_eq!(report.exit, Exit { code: 1, signal: 0 });
    let note = report.note.unwrap();
    assert!(note.contains("/proc/nope/out"), "{note}");

    let job = Job::batch(&node, "#!/no/such/interpreter\n");
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(report.exit, Exit { code: 2, signal: 0 }, "{report:?}");
    let out = read(&job.out());
    assert!(
        out.starts_with("slurmstepd: error: execve(): ") && out.contains("No such file"),
        "{out}"
    );
}

/// A script that leaves a child behind, both reporting that SIGTERM reached them.
const STUBBORN: &str = "#!/bin/sh\n\
    trap 'echo script got TERM; exit 5' TERM\n\
    sh -c 'trap \"echo child got TERM; exit\" TERM; echo $$ > child; while :; do sleep 0.05; done' &\n\
    wait\n";

fn cancelling_ends_every_process_and_says_why() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = Job::batch(&node, STUBBORN);
    let run = job.launch(&mut node);
    let child: u32 = line_of(&job.work().join("child")).parse().unwrap();
    let start = Instant::now();
    node.send(&CtlMsg::End {
        run,
        cause: EndCause::Cancelled(0),
    });
    let report = node.report(run);
    assert!(
        start.elapsed() < Duration::from_secs(4),
        "without waiting out the grace time"
    );
    assert_eq!(report.end, NodeEnd::Ended);
    assert_eq!(report.steps[0].state, JobState::Cancelled);
    assert!(!alive(child));
    let out = read(&job.out());
    assert!(out.contains("CANCELLED AT "), "{out}");
    assert!(out.contains(" DUE to SIGNAL Terminated ***"), "{out}");
    assert!(
        out.contains("child got TERM") && out.contains("script got TERM"),
        "{out}"
    );
}

fn what_ignores_sigterm_is_killed_after_the_grace_time() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = Job::batch(
        &node,
        "#!/bin/sh\ntrap '' TERM\nsleep 30 &\necho $! > child\nwait\n",
    );
    let run = job.launch(&mut node);
    let child: u32 = line_of(&job.work().join("child")).parse().unwrap();
    let start = Instant::now();
    node.send(&CtlMsg::End {
        run,
        cause: EndCause::Cancelled(0),
    });
    let report = node.report(run);
    // KillWait is one second here, but the least is five.
    let took = start.elapsed();
    assert!(
        took >= Duration::from_secs(5) && took < Duration::from_secs(10),
        "{took:?}"
    );
    assert_eq!(report.steps[0].exit.signal, 9, "{report:?}");
    assert!(!alive(child));
}

fn the_time_limit_ends_the_job() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let mut job = Job::batch(&node, "#!/bin/sh\nsleep 30\n");
    job.info.limit = Span::from_secs(1);
    let start = Instant::now();
    let run = job.launch(&mut node);
    let report = node.report(run);
    let took = start.elapsed();
    assert!(
        took >= Duration::from_millis(900) && took < Duration::from_secs(4),
        "{took:?}"
    );
    assert_eq!(report.end, NodeEnd::TimeLimit);
    assert_eq!(report.steps[0].state, JobState::Cancelled);
    let out = read(&job.out());
    assert!(
        out.contains("*** JOB ") && out.contains(" DUE TO TIME LIMIT ***"),
        "{out}"
    );
}

fn a_suspended_job_is_killed_outright() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = Job::batch(
        &node,
        "#!/bin/sh\ntrap 'echo asked; exit 0' TERM\necho up > up\nsleep 30 & wait\n",
    );
    let run = job.launch(&mut node);
    wait_until("the job", || job.work().join("up").exists());
    node.send(&CtlMsg::Freeze { run, on: true });
    let start = Instant::now();
    node.send(&CtlMsg::End {
        run,
        cause: EndCause::Cancelled(0),
    });
    let report = node.report(run);
    // Without the half minute of KillWait, and without a say in the matter.
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(report.steps[0].exit.signal, libc::SIGKILL as u8);
    assert!(!read(&job.out()).contains("asked"), "{}", read(&job.out()));
}

fn a_frozen_job_uses_no_time_and_a_new_limit_counts() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let mut job = Job::batch(
        &node,
        "#!/bin/sh\necho $$ > pid\nwhile :; do echo >> ticks; sleep 0.05; done\n",
    );
    // Leave headroom before Freeze arrives on loaded hosts; the post-thaw Limit
    // below still bounds total runtime to 2s running plus >=1s frozen.
    job.info.limit = Span::from_secs(5);
    let start = Instant::now();
    let run = job.launch(&mut node);
    let ticks = job.work().join("ticks");
    wait_until("the job to run", || ticks.exists());
    let pid: u32 = line_of(&job.work().join("pid")).parse().unwrap();
    node.send(&CtlMsg::Freeze { run, on: true });
    // By its group's freezer, or else by SIGSTOP. That takes a moment on a busy machine.
    wait_until("the job to be held", || {
        let shepherd = read(&node.spool(run).join("shepherd"));
        match shepherd.lines().find_map(|l| l.strip_prefix("group /")) {
            Some(group) => {
                let events = Path::new("/").join(group).join("cgroup.events");
                read(&events).contains("frozen 1")
            }
            None => stat(pid).is_some_and(|s| s.0 == 'T'),
        }
    });
    let before = read(&ticks).len();
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(read(&ticks).len(), before, "frozen");
    node.send(&CtlMsg::Freeze { run, on: false });
    node.send(&CtlMsg::Limit {
        run,
        limit: Span::from_secs(2),
    });
    let report = node.report(run);
    let took = start.elapsed();
    // Two seconds of running and at least one frozen.
    assert!(
        took >= Duration::from_secs(3) && took < Duration::from_secs(8),
        "{took:?}"
    );
    assert_eq!(report.end, NodeEnd::TimeLimit);
}

fn the_warning_signal_arrives_before_the_limit() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let mut job = Job::batch(
        &node,
        "#!/bin/sh\ntrap 'echo warned; exit 0' USR1\nsleep 30 &\nwait\n",
    );
    // Due late enough for the script to be there, even on a busy machine: what is due before
    // it runs is lost.
    job.info.limit = Span::from_secs(10);
    job.spec().warn = Some(WarnSignal {
        signal: libc::SIGUSR1,
        before: Span::from_secs(8),
        batch_only: true,
    });
    let start = Instant::now();
    let run = job.launch(&mut node);
    let report = node.report(run);
    let took = start.elapsed();
    assert!(
        took >= Duration::from_millis(1900) && took < Duration::from_secs(8),
        "{took:?}"
    );
    assert_eq!((report.end, report.exit), (NodeEnd::Ended, Exit::default()));
    assert!(read(&job.out()).contains("warned"));
}

fn signals_reach_the_script_or_the_steps() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = Job::batch(
        &node,
        "#!/bin/sh\ntrap 'echo got USR2; exit 7' USR2\necho ready > ready\nsleep 30 &\nwait\n",
    );
    let run = job.launch(&mut node);
    line_of(&job.work().join("ready"));
    // Without steps, a signal for steps reaches nothing.
    node.send(&CtlMsg::Signal {
        run,
        signal: libc::SIGUSR2,
        scope: SignalScope::Steps,
    });
    assert!(node.quiet(Duration::from_millis(300)));
    node.send(&CtlMsg::Signal {
        run,
        signal: libc::SIGUSR2,
        scope: SignalScope::Batch,
    });
    let report = node.report(run);
    assert_eq!(report.exit, Exit { code: 7, signal: 0 });
}

fn what_a_script_leaves_behind_is_killed() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    // One stays in the script's process group, one leaves it.
    let job = Job::batch(
        &node,
        "#!/bin/sh\nsleep 30 &\necho $! > one\nsetsid sleep 30 &\necho $! > two\nsleep 0.2\n",
    );
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(report.exit, Exit::default());
    for name in ["one", "two"] {
        let pid: u32 = line_of(&job.work().join(name)).parse().unwrap();
        wait_until("the leftover to die", || !alive(pid));
    }
}
