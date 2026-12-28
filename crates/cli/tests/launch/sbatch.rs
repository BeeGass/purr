//! `sbatch`: the script and its options, the environment of the job, waiting for it, and what
//! is refused.

use std::io::Write;
use std::process::Stdio;
use std::sync::Arc;

use purr_core::ids::JobId;
use purr_core::job::{JobState, Reason};
use purr_core::msg::{ApiError, ErrorCode, JobEvent, JobSel, Reply, Request};
use purr_core::scope::Cost;
use purr_core::spec::{JobKind, MemReq};
use purr_core::time::{Span, Time};
use purr_core::view::{Answer, JobsView, Query};
use purr_net::{ClientMsg, ServerMsg};

use crate::{Running, Site, exit_code, killed, record, script};

fn sbatch_submits_a_script() {
    let site = Site::new();
    std::fs::create_dir(site.path().join("logs")).unwrap();
    script(
        &site,
        "train.sh",
        "#!/bin/bash\n#SBATCH -p main --mem=2G -c4\n#SBATCH --time 1:30:00 # a comment\n\
         #SBATCH --output='logs/%j out'\n\necho hi\n#SBATCH --mem=9G\n",
    );
    let mut command = site.command("sbatch", &["train.sh", "one", "--two"]);
    command.env("WANTED", "yes");
    let sbatch = Running::quiet(command);
    let mut ctl = site.controller();
    let (spec, script, env) = ctl.submitted(41);
    assert_eq!(spec.kind, JobKind::Batch);
    assert_eq!(spec.name, "train.sh");
    assert_eq!(spec.partitions, ["main"]);
    assert_eq!(spec.res.mem, Some(MemReq::PerNode(2048)));
    assert_eq!(spec.res.cpus_per_task, Some(4));
    assert_eq!(spec.limit, Some(Span::from_mins(90)));
    assert_eq!(spec.argv, ["one", "--two"]);
    assert_eq!(spec.stdio.stdout.as_deref(), Some("logs/%j out"));
    assert_eq!(spec.stdio.stderr, None);
    assert_eq!(spec.cwd, site.path().to_str().unwrap());
    assert_eq!(spec.submit_line, "sbatch train.sh one --two");
    assert!(script.unwrap().starts_with("#!/bin/bash\n"));
    assert!(env.contains(&"WANTED=yes".to_owned()), "{env:?}");
    assert!(env.contains(&"SLURM_CPUS_PER_TASK=4".to_owned()));
    let submit_dir = format!("SLURM_SUBMIT_DIR={}", site.path().display());
    assert!(env.contains(&submit_dir), "{env:?}");
    let done = sbatch.finish();
    assert_eq!(
        (done.code, done.out.as_str()),
        (0, "Submitted batch job 41\n"),
        "{}",
        done.err
    );
    assert_eq!(done.err, "");
}

fn gpu_ratios_are_resolved_after_reading_all_sources() {
    let site = Site::new();
    script(
        &site,
        "gpu.sh",
        "#!/bin/sh\n#SBATCH -N2 --gpus-per-node=a100:2 --cpus-per-gpu=4\n",
    );
    let mut cmd = site.command("sbatch", &["--cpus-per-gpu=5", "gpu.sh"]);
    cmd.env("SBATCH_NTASKS_PER_GPU", "3");
    let sbatch = Running::quiet(cmd);
    let (spec, _, env) = site.controller().submitted(1);
    assert_eq!(
        (spec.res.ntasks, spec.res.ntasks_per_node),
        (Some(12), Some(6))
    );
    assert_eq!(spec.res.cpus_per_gpu(), 5);
    assert_eq!(spec.res.gres[0].model.as_deref(), Some("a100"));
    assert!(env.contains(&"SLURM_TRES_BIND=gres/gpu:single:3".into()));
    assert!(env.contains(&"SLURM_CPUS_PER_GPU=5".into()));
    assert_eq!(sbatch.finish().code, 0);
}

fn deadlines_use_the_begin_grammar_and_command_line_precedence() {
    let site = Site::new();
    script(
        &site,
        "when.sh",
        "#!/bin/sh\n#SBATCH --deadline=uts1900000000 --time=20 --time-min=4\n",
    );
    let cmd = site.command(
        "sbatch",
        &["--deadline=uts1900000300", "--time-min=8:01", "when.sh"],
    );
    let sbatch = Running::quiet(cmd);
    let (spec, _, _) = site.controller().submitted(1);
    assert_eq!(spec.deadline, Some(Time::from_secs(1_900_000_300)));
    assert_eq!(spec.limit, Some(Span::from_mins(20)));
    assert_eq!(spec.res.time_min(), Some(Span::from_mins(9)));
    assert_eq!(sbatch.finish().code, 0);
    for bad in ["--time-min=0", "--time-min=-1", "--time-min=wrong"] {
        let output = Running::quiet(site.command("sbatch", &[bad, "--wrap=true"])).finish();
        assert!(output.err.contains("Invalid --time-min"), "{}", output.err);
    }
    let step = site.command("srun", &["--jobid=4", "--deadline=now+1hour", "true"]);
    let result = Running::quiet(step).finish();
    assert!(
        result
            .err
            .contains("--deadline applies only to a new job allocation"),
        "{}",
        result.err
    );
}

fn sbatch_wraps_and_prints_the_bare_id() {
    let site = Site::new();
    std::fs::create_dir(site.path().join("logs")).unwrap();
    let args = [
        "--parsable",
        "--kill-on-invalid-dep=yes",
        "--dependency=afterok:12",
        "--output=logs/%j.out",
        "--error=logs/%j.out",
        "--time=2h30m",
        "--mem=1.5G",
        "--wrap=python train.py 'a b'",
    ];
    let sbatch = Running::quiet(site.command("sbatch", &args));
    let mut ctl = site.controller();
    let (spec, script, _) = ctl.submitted(7);
    assert_eq!(spec.limit, Some(Span::from_mins(150)));
    assert_eq!(spec.res.mem, Some(MemReq::PerNode(1536)));
    assert_eq!(
        script.unwrap(),
        "#!/bin/sh\n# This script was created by sbatch --wrap.\n\npython train.py 'a b'\n"
    );
    assert_eq!(spec.name, "wrap");
    assert_eq!(spec.kill_on_invalid_dep, Some(true));
    assert!(spec.dependency.is_some());
    let done = sbatch.finish();
    assert_eq!(
        (done.code, done.out.as_str(), done.err.as_str()),
        (0, "7\n", "")
    );
}

fn the_command_line_beats_the_environment_which_beats_the_script() {
    let site = Site::new();
    let body = "#!/bin/sh\n#SBATCH -J script -t 5 --mem-per-cpu=100 -p script\n";
    script(&site, "job.sh", body);
    let mut command = site.command("sbatch", &["--mem=1G", "job.sh"]);
    command
        .env("SBATCH_TIMELIMIT", "10")
        .env("SBATCH_MEM_PER_NODE", "200")
        .env("SBATCH_JOB_NAME", "env")
        .env("SBATCH_HOLD", "1");
    let sbatch = Running::quiet(command);
    let mut ctl = site.controller();
    let (spec, ..) = ctl.submitted(1);
    assert_eq!(spec.name, "env");
    assert_eq!(spec.partitions, ["script"]);
    assert_eq!(spec.limit, Some(Span::from_mins(10)));
    assert_eq!(spec.res.mem, Some(MemReq::PerNode(1024)));
    assert!(!spec.hold, "SBATCH_HOLD is not a variable sbatch reads");
    assert_eq!(sbatch.finish().code, 0);
}

fn sbatch_reads_the_script_from_standard_input() {
    let site = Site::new();
    let mut command = site.command("sbatch", &["--array=1-3%2"]);
    command.stdin(Stdio::piped());
    let mut sbatch = Running::start(command);
    let mut input = sbatch.child.stdin.take().unwrap();
    input.write_all(b"#!/bin/sh\ntrue\n").unwrap();
    drop(input);
    let mut ctl = site.controller();
    let (spec, ..) = ctl.submitted(5);
    assert_eq!(spec.name, "sbatch");
    assert_eq!(spec.stdio.stdout.as_deref(), Some("slurm-%A_%a.out"));
    assert_eq!(spec.array.unwrap().max_running, Some(2));
    assert_eq!(sbatch.finish().out, "Submitted batch job 5\n");
}

fn sbatch_rejects_what_is_not_a_script() {
    let site = Site::new();
    let cases: [(&[u8], &str); 5] = [
        (b"", "sbatch: error: Batch script is empty!\n"),
        (
            b"\n \n",
            "sbatch: error: Batch script contains only whitespace!\n",
        ),
        (
            b"echo\n",
            "sbatch: error: This does not look like a batch script.  The first\n\
             sbatch: error: line must start with #! followed by the path to an interpreter.\n\
             sbatch: error: For instance: #!/bin/sh\n",
        ),
        (
            b"#!/bin/sh\r\ntrue\r\n",
            "sbatch: error: Batch script contains DOS line breaks (\\r\\n)\n\
             sbatch: error: instead of expected UNIX line breaks (\\n).\n",
        ),
        (
            b"#!/bin/sh\n\0\n",
            "sbatch: error: The Slurm controller does not allow scripts that\n\
             sbatch: error: contain a NULL character '\\0'.\n",
        ),
    ];
    for (text, said) in cases {
        std::fs::write(site.path().join("s"), text).unwrap();
        let done = Running::quiet(site.command("sbatch", &["s"])).finish();
        assert_eq!((done.code, done.err.as_str()), (1, said));
    }
}

fn sbatch_complains_in_the_words_of_slurm() {
    let site = Site::new();
    let cases: [(&[&str], i32, &str); 10] = [
        (
            &["--foo", "--wrap=true"],
            255,
            "sbatch: unrecognized option '--foo'\nTry \"sbatch --help\" for more information\n",
        ),
        (
            &["--time=abc", "--wrap=true"],
            255,
            "sbatch: error: Invalid --time specification\n",
        ),
        (
            &["-n", "0", "--wrap=true"],
            1,
            "sbatch: error: Invalid numeric value \"0\" for --ntasks.\n",
        ),
        (
            &["--wrap=true", "script"],
            1,
            "sbatch: error: Script arguments not permitted with --wrap option\n",
        ),
        (
            &["--mem=1G", "--mem-per-cpu=1G", "--wrap=true"],
            1,
            "sbatch: fatal: --mem, --mem-per-cpu, and --mem-per-gpu are mutually exclusive.\n",
        ),
        (
            &["-N", "4-2", "--wrap=true"],
            255,
            "sbatch: error: Maximum node count 2 is less than minimum node count 4\n",
        ),
        (
            &["--reservation=a,b", "--wrap=true"],
            1,
            "sbatch: error: --reservation=a,b is not supported by purr\n",
        ),
        (
            &["/nonexistent"],
            1,
            "sbatch: error: Unable to open file /nonexistent\n",
        ),
        (
            &["--deadline=abc", "--wrap=true"],
            255,
            "Invalid time specification (pos=0): abc\nsbatch: error: Invalid --deadline \
             specification\n",
        ),
        (
            &["--begin=abc", "--wrap=true"],
            255,
            "Invalid time specification (pos=0): abc\nsbatch: error: Invalid --begin \
             specification\n",
        ),
    ];
    for (args, code, said) in cases {
        let done = Running::quiet(site.command("sbatch", args)).finish();
        assert_eq!((done.code, done.err.as_str()), (code, said), "{args:?}");
    }
    script(&site, "d", "#!/bin/sh\n#SBATCH nonsense\n");
    let done = Running::quiet(site.command("sbatch", &["d"])).finish();
    let said = "sbatch: error: Invalid directive found in batch script: nonsense\n";
    assert_eq!((done.code, done.err.as_str()), (255, said));
}

fn sbatch_reports_refusals_and_waits_out_a_full_controller() {
    let site = Site::new();
    let sbatch = Running::quiet(site.command("sbatch", &["--wrap=true"]));
    let mut ctl = site.controller();
    ctl.submission();
    ctl.reply(Reply::Refused(ApiError::from(ErrorCode::TooManyJobs)));
    ctl.submission();
    ctl.reply(Reply::Refused(ApiError::new(
        ErrorCode::Memory,
        "48G at most",
    )));
    let done = sbatch.finish();
    assert_eq!(done.code, 1);
    assert_eq!(
        done.err,
        "sbatch: error: Slurm temporarily unable to accept job, sleeping and retrying\n\
         sbatch: error: Batch job submission failed: Memory specification can not be \
         satisfied\nsbatch: error: 48G at most\n"
    );
}

fn sbatch_says_when_there_is_no_controller() {
    let site = Site::new();
    std::fs::remove_file(site.path().join("ctl.sock")).unwrap();
    let mut command = site.command("sbatch", &["--wrap=true"]);
    command.env("SLURM_EXIT_ERROR", "9");
    let done = Running::quiet(command).finish();
    assert_eq!(done.code, 9);
    assert_eq!(
        done.err,
        "sbatch: error: Batch job submission failed: Unable to contact slurm controller \
         (connect failure)\n"
    );
}

fn sbatch_tests_without_submitting() {
    let site = Site::new();
    let sbatch = Running::quiet(site.command("sbatch", &["--test-only", "--wrap=true"]));
    let mut ctl = site.controller();
    let (.., test) = ctl.submission();
    assert!(test);
    ctl.reply(Reply::Estimate {
        start: Time::from_secs(0),
        partition: "p".into(),
        nodes: vec!["n1".into(), "n2".into()],
        cpus: 8,
        cost: Cost::default(),
        left: (None, None),
        credits: None,
    });
    let done = sbatch.finish();
    assert_eq!(done.code, 0);
    let said = done.err.as_str();
    assert!(said.starts_with("sbatch: Job 0 to start at 19"), "{said}");
    let rest = " a using 8 processors on nodes n[1-2] in partition p\n";
    assert!(said.ends_with(rest), "{said}");
}

fn sbatch_waits_for_every_task_of_an_array() {
    let site = Site::new();
    let args = ["--wait", "--array=0-1", "--wrap=true"];
    let sbatch = Running::quiet(site.command("sbatch", &args));
    let mut ctl = site.controller();
    ctl.submitted(10);
    for job in [10, 11] {
        assert_eq!(ctl.request(), Request::Watch(JobId(job)));
        ctl.event(JobEvent::Waiting(Reason::Priority));
    }
    ctl.event(JobEvent::Finished(record(
        11,
        JobState::Failed,
        exit_code(4),
    )));
    // The controller goes away and comes back.
    drop(ctl);
    let mut ctl = site.controller();
    assert_eq!(ctl.request(), Request::Watch(JobId(10)));
    ctl.event(JobEvent::Finished(record(10, JobState::Failed, killed(9))));
    let done = sbatch.finish();
    assert_eq!(
        (done.code, done.out.as_str()),
        (4, "Submitted batch job 10\n")
    );
}

/// A job that was purged before `sbatch` could ask for it again still has a record that says
/// how it went.
fn sbatch_takes_the_result_of_a_purged_job_from_its_record() {
    let site = Site::new();
    let sbatch = Running::quiet(site.command("sbatch", &["--wait", "--wrap=false"]));
    let mut ctl = site.controller();
    ctl.submitted(10);
    assert_eq!(ctl.request(), Request::Watch(JobId(10)));
    ctl.event(JobEvent::Waiting(Reason::Priority));
    // The controller goes away, and by the time it is heard again the job is out of memory.
    drop(ctl);
    let mut ctl = site.controller();
    assert_eq!(ctl.request(), Request::Watch(JobId(10)));
    ctl.reply(Reply::Refused(ErrorCode::InvalidJobId.into()));
    let mut asked = site.controller();
    let ClientMsg::Query(Query::History(filter)) = asked.receive() else {
        panic!("not asked for the record");
    };
    assert_eq!(filter.jobs, [JobSel::job(JobId(10))]);
    let view = JobsView {
        jobs: vec![Arc::new(*record(10, JobState::Failed, exit_code(3)))],
        ..JobsView::default()
    };
    asked.send(&ServerMsg::Answer(Answer::History(view)));
    assert_eq!(sbatch.finish().code, 3);
}

fn directive_and_environment_precedence_preserves_literals() {
    let site = Site::new();
    script(
        &site,
        "job",
        "#!/bin/sh\n#SBATCH --switches=3@5m --job-name='a#b $USER' --comment=a\\ b\ntrue\n",
    );
    for (args, count, seconds) in [
        (vec!["job"], 3, 120),
        (vec!["--switches=4@1m", "job"], 4, 60),
    ] {
        let mut command = site.command("sbatch", &args);
        command
            .env("SBATCH_WAIT4SWITCH", "2m")
            .env("SLURM_UMASK", "0077");
        let child = Running::quiet(command);
        let mut ctl = site.controller();
        let (spec, _, _) = ctl.submitted(1);
        assert_eq!(
            spec.res.switches(),
            Some((count, Some(Span::from_secs(seconds))))
        );
        assert_eq!(spec.name, "a#b $USER");
        assert_eq!(spec.comment.as_deref(), Some("a b"));
        assert_eq!(spec.umask, 0o077);
        assert_eq!(child.finish().code, 0);
    }
    for (name, line, reason) in [
        ("quote", "--job-name='bad", "unterminated quote"),
        ("escape", "--comment=bad\\", "unfinished backslash escape"),
    ] {
        script(&site, name, &format!("#!/bin/sh\n#SBATCH {line}\ntrue\n"));
        let done = Running::quiet(site.command("sbatch", &[name])).finish();
        assert!(
            done.code != 0 && done.err.contains("line 2") && done.err.contains(reason),
            "{}",
            done.err
        );
    }
    std::fs::write(site.path().join("bad-env"), b"ONE=1\0not_an_assignment\0").unwrap();
    let done =
        Running::quiet(site.command("sbatch", &["--export-file=bad-env", "--wrap=true"])).finish();
    assert!(
        done.code != 0 && done.err.contains("NAME=value"),
        "{}",
        done.err
    );
}

fn export_chooses_the_environment() {
    let site = Site::new();
    let cases = [
        ("NONE", vec!["SLURM_KEPT=1"], vec!["A=1", "B=2"]),
        ("A,C=3", vec!["A=1", "C=3", "SLURM_KEPT=1"], vec!["B=2"]),
        ("ALL,A=x", vec!["A=x", "B=2"], vec![]),
    ];
    for (export, kept, gone) in cases {
        let option = format!("--export={export}");
        let mut command = site.command("sbatch", &[&option, "--wrap=true"]);
        command.env("A", "1").env("B", "2").env("SLURM_KEPT", "1");
        // A job acts on the cluster it runs on, whatever the submitter had set.
        command.env("SALLOC_CLUSTERS", "elsewhere");
        let sbatch = Running::quiet(command);
        let mut ctl = site.controller();
        let (.., env) = ctl.submitted(1);
        for wanted in kept {
            assert!(env.contains(&wanted.to_owned()), "{export}: {env:?}");
        }
        for unwanted in gone {
            assert!(!env.contains(&unwanted.to_owned()), "{export}: {env:?}");
        }
        assert!(env.contains(&format!("SLURM_EXPORT_ENV={export}")));
        assert!(!env.iter().any(|v| v.contains("_CLUSTERS=")), "{env:?}");
        assert_eq!(sbatch.finish().code, 0);
    }
}

fn sbatch_takes_variables_from_a_file_and_limits_from_its_caller() {
    let site = Site::new();
    std::fs::write(site.path().join("vars"), "FROM_FILE=two\nlines\0B=3\0").unwrap();
    let args = ["--export-file=vars", "--propagate=NOFILE", "--wrap=true"];
    let script = "ulimit -S -n 123; exec \"$0\" \"$@\"";
    let sbatch = Running::quiet(site.shell(script, "sbatch", &args));
    let mut ctl = site.controller();
    let (spec, _, env) = ctl.submitted(1);
    for wanted in ["FROM_FILE=two\nlines", "B=3"] {
        assert!(env.contains(&wanted.to_owned()), "{env:?}");
    }
    // Numbered as the node numbers it, wherever it was asked for.
    assert_eq!(spec.rlimits, [(7, 123)]);
    assert_eq!(sbatch.finish().code, 0);
}

fn a_nested_submission_forgets_the_outer_job() {
    let site = Site::new();
    let mut command = site.command("sbatch", &["-c2", "--wrap=true"]);
    command
        .env("SLURM_JOB_ID", "3")
        .env("SLURM_STEP_ID", "0")
        .env("SLURM_CPUS_PER_TASK", "16")
        .env("SLURM_MEM_PER_NODE", "100")
        .env("SLURM_NTASKS", "8");
    let sbatch = Running::quiet(command);
    let mut ctl = site.controller();
    let (spec, _, env) = ctl.submitted(4);
    assert_eq!(spec.res.ntasks, None);
    assert!(env.contains(&"SLURM_CPUS_PER_TASK=2".to_owned()), "{env:?}");
    for gone in ["SLURM_STEP_ID", "SLURM_MEM_PER_NODE", "SLURM_NTASKS"] {
        assert!(
            !env.iter().any(|v| v.starts_with(&format!("{gone}="))),
            "{gone}"
        );
    }
    assert_eq!(sbatch.finish().code, 0);
}

tests![
    sbatch_submits_a_script,
    gpu_ratios_are_resolved_after_reading_all_sources,
    deadlines_use_the_begin_grammar_and_command_line_precedence,
    sbatch_wraps_and_prints_the_bare_id,
    the_command_line_beats_the_environment_which_beats_the_script,
    sbatch_reads_the_script_from_standard_input,
    sbatch_rejects_what_is_not_a_script,
    sbatch_complains_in_the_words_of_slurm,
    sbatch_reports_refusals_and_waits_out_a_full_controller,
    sbatch_says_when_there_is_no_controller,
    sbatch_tests_without_submitting,
    sbatch_waits_for_every_task_of_an_array,
    sbatch_takes_the_result_of_a_purged_job_from_its_record,
    export_chooses_the_environment,
    directive_and_environment_precedence_preserves_literals,
    sbatch_takes_variables_from_a_file_and_limits_from_its_caller,
    a_nested_submission_forgets_the_outer_job,
];
