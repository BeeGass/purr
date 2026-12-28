use std::sync::Arc;

use purr_core::bits::BitSet;
use purr_core::job::{Exit, Job, JobState, Reason, Step, StepId, Usage};
use purr_core::time::Time;

use super::fields::all_fields;
use super::*;
use crate::Stop;
use crate::facts::fixture::{NOW, config, job, start, view};

/// Everything since well before the fixtures, so the local midnight does not matter.
const SINCE: &str = "-Suts1000000000";

fn options(args: &[&str]) -> Result<Options, Stop> {
    let args = args.iter().map(|a| (*a).to_owned()).collect();
    parse(args, &|_| None, Time::from_secs(NOW))
}

fn render_jobs(args: &[&str], jobs: Vec<Job>) -> String {
    let mut args = args.to_vec();
    args.push("--allusers");
    let options = options(&args).unwrap();
    let cluster = Cluster {
        view: view(jobs),
        config: Some(Box::new(config())),
        nodes: None,
        qos: std::collections::BTreeMap::default(),
    };
    let people = People::of(&[(1000, "alice")]);
    if options.json {
        json(&[cluster], &options, &["sacct"])
    } else {
        render(&[cluster], &people, &options, &TimeStyle::Standard)
    }
}

fn step(id: StepId, name: &str, rss: u64, state: JobState, exit: Exit) -> Step {
    Step {
        id,
        name: name.into(),
        start: Time::from_secs(NOW - 300),
        end: Time::from_secs(NOW - 63),
        exit,
        state,
        tasks: 1,
        cpus: 4,
        nodes: 1,
        usage: Usage {
            user_us: 1_500_000,
            sys_us: 250_000,
            max_rss_kb: rss,
            ..Usage::default()
        },
    }
}

#[test]
fn capacity_is_declared_once_in_history_not_repeated_per_step() {
    let mut record = finished();
    Arc::make_mut(&mut record.spec)
        .res
        .set_extras(|e| e.budget.watts = 175);
    let json = render_jobs(&[SINCE, "--json"], vec![record]);
    assert_eq!(json.matches("\"power_watts\": 175").count(), 1, "{json}");
    assert!(!json.contains("\"io_mibps\""));
}

/// A finished batch job with one srun step inside, which ran out of memory.
fn finished() -> Job {
    let mut job = job(90, JobState::OutOfMemory);
    start(&mut job, 0, NOW - 300);
    job.active = BitSet::default();
    job.end = Some(Time::from_secs(NOW - 63));
    job.exit = Exit {
        code: 0,
        signal: 125,
    };
    job.reason = Reason::OutOfMemory;
    let oom = job.exit;
    let ok = Exit::default();
    job.steps = vec![
        step(StepId::Batch, "batch", 1840, JobState::Completed, ok),
        step(
            StepId::Num(0),
            "python",
            8_388_608,
            JobState::OutOfMemory,
            oom,
        ),
    ];
    job
}

#[test]
fn explicit_user_patterns_filter_the_rows_returned_to_the_caller() {
    let list = |user| {
        render_jobs(
            &[SINCE, "-n", "-X", "-P", "-u", user, "-o", "JobID"],
            vec![finished()],
        )
    };
    assert_eq!(list("ali*,99991"), "90\n");
    assert_eq!(list("other*,99991"), "");
}

#[test]
fn the_default_table_is_slurms() {
    assert_eq!(
        render_jobs(&[SINCE], vec![finished()]),
        "JobID           JobName  Partition    Account  AllocCPUS      State ExitCode \n\
         ------------ ---------- ---------- ---------- ---------- ---------- -------- \n\
         90                train       main                     4 OUT_OF_ME+    0:125 \n\
         90.batch          batch                                4  COMPLETED      0:0 \n\
         90.0             python                                4 OUT_OF_ME+    0:125 \n"
    );
}

#[test]
fn the_inventory_formats_give_one_row_each() {
    let format = "JobID,State,ExitCode,Elapsed,Timelimit,ReqMem,MaxRSS";
    let out = render_jobs(&["-n", "-P", "-j", "90", "-o", format], vec![finished()]);
    assert_eq!(
        out,
        "90|OUT_OF_MEMORY|0:125|00:03:57|01:00:00|8G|\n\
         90.batch|COMPLETED|0:0|00:03:57|||1840K\n\
         90.0|OUT_OF_MEMORY|0:125|00:03:57|||8G\n"
    );
    let out = render_jobs(&["-nPX", "-j90", "-oJobIDRaw,State"], vec![finished()]);
    assert_eq!(out, "90|OUT_OF_MEMORY\n");
    let out = render_jobs(
        &[
            "-j",
            "90",
            "-X",
            "--noheader",
            "--parsable2",
            "--format=JobID,State%100,ElapsedRaw,AllocTRES%150,ExitCode",
        ],
        vec![finished()],
    );
    assert_eq!(
        out,
        "90|OUT_OF_MEMORY|237|billing=4,cpu=4,mem=8G,node=1|0:125\n"
    );
    let only_step = render_jobs(
        &["-nP", "-j", "90.0", "-o", "JobID,JobName"],
        vec![finished()],
    );
    assert_eq!(only_step, "90.0|python\n");
}

#[test]
fn widths_cut_text_and_keep_numbers() {
    let mut cancelled = job(91, JobState::Cancelled);
    cancelled.cancelled_by = Some(1000);
    cancelled.end = Some(Time::from_secs(NOW - 10));
    cancelled.start = cancelled.end;
    Arc::make_mut(&mut cancelled.spec).name = "a-long-job-name".into();
    let out = render_jobs(
        &[
            SINCE,
            "-X",
            "-o",
            "JobID,JobName%30,State,Start,NodeList,ElapsedRaw%1,stat%-6",
        ],
        vec![cancelled],
    );
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
        lines[2],
        "91                          a-long-job-name CANCELLED+                None   None assigned 0 CANCE+ "
    );
    let full = render_jobs(
        &[SINCE, "-nPX", "-o", "State"],
        vec![{
            let mut c = job(91, JobState::Cancelled);
            c.cancelled_by = Some(1000);
            c.end = Some(Time::from_secs(NOW));
            c
        }],
    );
    assert_eq!(full, "CANCELLED by 1000\n");
    let brief = render_jobs(&[SINCE, "-b", "-j", "90", "-p"], vec![finished()]);
    assert_eq!(brief.lines().next(), Some("JobID|State|ExitCode|"));
    let header = render_jobs(&[SINCE, "-X", "-o", "jobname%6"], Vec::new());
    assert_eq!(header, "JobNam \n------ \n");
}

#[test]
fn units_apply_to_every_size() {
    let out = |units: &str| {
        let format = "ReqMem,MaxRSS,AllocTRES";
        render_jobs(&[units, "-nP", "-j", "90", "-o", format], vec![finished()])
    };
    assert_eq!(
        out("--units=K").lines().next(),
        Some("8388608K||billing=4,cpu=4,mem=8388608K,node=1")
    );
    assert_eq!(
        out("--units=M").lines().nth(1),
        Some("|1.80M|cpu=4,mem=8192M,node=1")
    );
    assert_eq!(
        out("--units=M").lines().nth(2),
        Some("|8192M|cpu=4,mem=8192M,node=1")
    );
    assert_eq!(
        out("--noconvert").lines().next(),
        Some("8192M||billing=4,cpu=4,mem=8192M,node=1")
    );
}

#[test]
fn accounting_columns_of_a_finished_job() {
    let format = "DerivedExitCode,Planned,CPUTime,CPUTimeRAW,TotalCPU,UserCPU,Flags,Priority,Reason,Restarts,ReqCPUS,ReqNodes,User,AllocNodes,NTasks";
    let out = render_jobs(&["-nP", "-X", "-j", "90", "-o", format], vec![finished()]);
    assert_eq!(
        out,
        "0:125|00:05:00|00:15:48|948|00:03.500|00:00:03|SchedMain,StartReceived|1000000|None|0|4|1|alice|1|\n"
    );
    let steps = render_jobs(&["-nP", "-j", "90.batch", "-o", format], vec![finished()]);
    assert_eq!(steps, "||00:15:48|948|00:01.750|00:01.500|||||4|1||1|1\n");
}

#[test]
fn the_window_and_states_select_jobs() {
    let mut running = job(92, JobState::Running);
    start(&mut running, 0, NOW - 100);
    let mut held = job(93, JobState::Pending);
    held.reason = Reason::JobHeldUser;
    held.hold = Some(purr_core::job::Hold::User);
    let jobs = vec![finished(), running, held];
    let ids = |args: &[&str]| {
        let mut args = args.to_vec();
        args.extend(["-nPX", "-oJobID"]);
        render_jobs(&args, jobs.clone()).replace('\n', " ")
    };
    // Held jobs were never eligible.
    assert_eq!(ids(&[SINCE]), "90 92 ");
    assert_eq!(ids(&["-j", "90,92,93"]), "90 92 93 ");
    assert_eq!(ids(&[SINCE, "-s", "R"]), "");
    assert_eq!(ids(&[SINCE, "-s", "R", "-E", "now"]), "90 92 ");
    assert_eq!(ids(&["-s", "R"]), "92 ");
    assert_eq!(ids(&[SINCE, "--state=OOM,F", "--endtime=now"]), "90 ");
    // Before anything was eligible; a job that has not ended is in every later window.
    assert_eq!(ids(&["-Suts1000000000", "-Euts1000000001"]), "");
    assert_eq!(ids(&["-Suts1900000000", "-Euts1900000001"]), "92 ");
    assert_eq!(ids(&[SINCE, "-u", "root"]), "");
    let steps = render_jobs(&["-nP", "-j", "92", "-oJobID,State,End"], jobs.clone());
    assert_eq!(steps.lines().nth(1), Some("92.batch|RUNNING|Unknown"));
}

#[test]
fn requeued_attempts_show_once_unless_asked() {
    let mut first = job(94, JobState::Cancelled);
    first.end = Some(Time::from_secs(NOW - 200));
    let mut second = job(94, JobState::Completed);
    second.attempt = 1;
    second.submit = Time::from_secs(NOW - 100);
    second.end = Some(Time::from_secs(NOW - 50));
    let jobs = vec![first, second];
    let out = |args: &[&str]| {
        let mut args = args.to_vec();
        args.extend(["-nPX", "-j94", "-oState,Restarts"]);
        render_jobs(&args, jobs.clone())
    };
    assert_eq!(out(&[]), "COMPLETED|1\n");
    assert_eq!(out(&["-D"]), "CANCELLED|0\nCOMPLETED|1\n");
}

#[test]
fn json_documents_have_the_fields_tools_read() {
    let out = render_jobs(&["--json", "-j", "90"], vec![finished()]);
    for piece in [
        "\"job_id\": 90",
        "\"current\": [\n          \"OUT_OF_MEMORY\"\n        ]",
        "\"id\": \"90.batch\"",
        "\"name\": \"125\"",
        "\"elapsed\": 237",
    ] {
        assert!(out.contains(piece), "{piece} in {out}");
    }
}

#[test]
fn mistakes_end_with_slurms_words() {
    let fail = |args: &[&str]| match options(args) {
        Err(Stop::Fail(text)) => text,
        other => panic!("{args:?} gave {other:?}"),
    };
    assert_eq!(
        fail(&["-j", "abc"]),
        "sacct: fatal: Bad job/step specified: abc\n"
    );
    assert_eq!(
        fail(&["-o", "foo"]),
        "sacct: error: Invalid field requested: \"foo\"\n"
    );
    assert!(fail(&["-S", "now", "-E", "now-1hour"]).contains("requested is after end time"));
    assert!(fail(&["-S", "bogus"]).starts_with("Invalid time specification"));
    assert_eq!(
        fail(&["-s", "XX"]),
        "sacct: fatal: unrecognized job state value 'XX'\n"
    );
    assert!(fail(&["--units=Q"]).ends_with("sacct: fatal: Invalid unit type\n"));
    assert!(fail(&["-B"]).contains("'-j' option"));
    let Err(Stop::Print(help)) = options(&["--helpformat"]) else {
        panic!("help");
    };
    assert_eq!(
        help.lines().next(),
        Some("Account             AdminComment        AllocCPUS           AllocNodes         ")
    );
}

#[test]
fn every_field_answers() {
    let out = render_jobs(&["-j", "90", "-o", "ALL", "-p"], vec![finished()]);
    let header: Vec<&str> = out.lines().next().unwrap_or_default().split('|').collect();
    assert_eq!(header.len(), all_fields().count() + 1);
    let row = out.lines().nth(1).unwrap_or_default();
    assert_eq!(row.split('|').count(), header.len());
}

#[test]
fn measured_step_fields_do_not_inherit_another_steps_gpu_or_add_parent_and_child() {
    use purr_core::job::{Energy, GpuSamples, Measurements, Oom, Throttling};
    let mut record = finished();
    let mut gpu = GpuSamples::default();
    gpu.observe(Some(80), 500);
    gpu.observe(Some(40), 1500);
    let counters = Measurements {
        cpu: Some(Throttling {
            nodes: 1,
            periods: 9,
            throttled: 3,
            throttled_us: 42,
        }),
        oom: Some(Oom {
            nodes: 1,
            events: 3,
            kills: 2,
        }),
        energy: Some(Energy {
            mj: 2105,
            observed_us: 2000,
        }),
        gpu: Some(gpu),
        ..Measurements::default()
    };
    record.usage.measurements = Some(counters);
    record.usage.gpu_mem_mb = 88;
    record.steps[0].usage.measurements = Some(Measurements::default());
    record.steps[1].usage.measurements = Some(counters);
    record.steps[1].usage.gpu_mem_mb = 60;
    let cols = "JobID,CPUThrottledUS,OOMKills,GPUMemMaxMiB,GPUUtilAvg,GPUUtilMax,GPUEnergyMJ,ConsumedEnergy,ConsumedEnergyRaw";
    let out = render_jobs(&["-nP", "-j", "90", "-o", cols], vec![record.clone()]);
    assert_eq!(
        out,
        "90|42|2|88|50|80|2105|2.105|2\n90.batch||||||||\n90.0|42|2|60|50|80|2105|2.105|2\n"
    );
    let json = render_jobs(&["--json", "-j", "90"], vec![record]);
    assert_eq!(json.matches("\"gpu_energy_mj\": 2105").count(), 2);
    assert_eq!(json.matches("\"oom_kills\": 2").count(), 2);
    assert_eq!(json.matches("\"gpu_mem_max_mib\": 60").count(), 1);
    assert_eq!(json.matches("\"step_cpu_throttled_us\": 42").count(), 1);
}

#[test]
fn gpu_figures_go_to_the_step_that_did_the_work() {
    let mut job = finished();
    // Odd ids of the fixture hold a GPU.
    job.id.0 = 91;
    start(&mut job, 0, NOW - 300);
    job.usage.gpu_us = 60_000_000;
    job.usage.gpu_mem_mb = 2048;
    let fields = [
        "-nP",
        "-j",
        "91",
        "-o",
        "JobID,TRESUsageInAve,TRESUsageInTot",
    ];
    let out = render_jobs(&fields, vec![job.clone()]);
    let gpu = "gres/gpumem=2G,gres/gpuutil=25";
    let cpu = "cpu=00:00:01,fs/disk=0.00M";
    assert_eq!(
        out,
        format!(
            "91||\n91.batch|{cpu},{gpu},mem=1840K|{cpu},{gpu},mem=1840K\n\
             91.0|{cpu},mem=8G|{cpu},mem=8G\n"
        )
    );
    let json = render_jobs(&["--json", "-j", "91"], vec![job]);
    for part in [
        "\"name\": \"gpuutil\",\n",
        "\"id\": 1003,\n",
        "\"count\": 2147483648\n",
    ] {
        assert!(json.contains(part), "{part:?} in\n{json}");
    }
}

#[test]
fn text_of_other_users_cannot_reach_the_terminal() {
    let mut job = finished();
    let spec = Arc::make_mut(&mut job.spec);
    spec.name = "x\n91|y".into();
    spec.submit_line = "sbatch --wrap='a\n\tb \x1b]0;t\x07'".into();
    for style in ["-P", "-n"] {
        let columns = "-oJobName%20,SubmitLine%40";
        let out = render_jobs(&[style, "-X", SINCE, columns], vec![job.clone()]);
        assert!(out.contains("x?91|y"), "{out:?}");
        assert!(out.contains("sbatch --wrap='a\n\tb ?]0;t?'"), "{out:?}");
        assert!(!out.contains(['\x1b', '\x07']), "{out:?}");
    }
}

#[test]
fn in_agent_mode_records_are_lines_of_json() {
    let env = |name: &str| (name == "PURR_AGENT").then(|| "1".to_owned());
    let parse = |args: &[&str]| {
        let args = args.iter().map(|a| (*a).to_owned()).collect();
        parse(args, &env, Time::from_secs(NOW)).unwrap()
    };
    let options = parse(&["--allusers", SINCE, "--scope=s"]);
    assert_eq!((options.agent, options.scope.as_deref()), (true, Some("s")));
    let mut running = job(81, JobState::Running);
    start(&mut running, 0, NOW - 60);
    let cluster = Cluster {
        view: view(vec![running, job(82, JobState::Pending)]),
        config: Some(Box::new(config())),
        nodes: None,
        qos: std::collections::BTreeMap::default(),
    };
    let text = lines(&[cluster], &options);
    let states: Vec<bool> = text
        .lines()
        .zip([
            r#""job":81,"name":"train","state":"RUNNING""#,
            r#""job":82,"#,
        ])
        .map(|(line, start)| line.contains(start))
        .collect();
    assert_eq!(states, [true, true], "{text}");
    assert!(!parse(&["-P"]).agent);
    assert!(!parse(&["--format=JobID"]).agent);
}
