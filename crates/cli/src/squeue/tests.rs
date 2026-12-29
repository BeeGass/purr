use std::sync::Arc;

use purr_core::bits::BitSet;

use purr_core::ids::{JobId, PartIdx};
use purr_core::job::{EndCause, Ending, Exit, Hold, Job, JobState, Reason};
use purr_core::time::Time;

use super::columns::COLUMNS;
use super::*;
use crate::Stop;
use crate::facts::fixture::{NOW, config, job, start, task, view};
use crate::table::{self, Heading};

fn options(args: &[&str]) -> Result<Options, Stop> {
    let args = args.iter().map(|a| (*a).to_owned()).collect();
    parse(args, &|_| None)
}

fn list_view(args: &[&str], view: &JobsView) -> String {
    let options = options(args).unwrap();
    let (config, people) = (config(), People::of(&[(1000, "alice")]));
    let facts = Facts {
        view,
        config: Some(&config),
        people: &people,
    };
    let style = TimeStyle::Standard;
    let look = Look {
        facts,
        style: &style,
        options: &options,
        set_limit: 63,
    };
    render(&look)
}

fn jobs() -> Vec<Job> {
    let mut running = job(81, JobState::Running);
    start(&mut running, 0, NOW - 125);
    let mut waiting = job(82, JobState::Pending);
    waiting.reason = Reason::Resources;
    let mut done = job(80, JobState::Completed);
    start(&mut done, 0, NOW - 500);
    done.end = Some(Time::from_secs(NOW - 400));
    done.active = BitSet::default();
    vec![done, running, waiting]
}

#[test]
fn patterns_are_matched_against_the_returned_login_names() {
    let mut jobs = view(jobs());
    jobs.users = vec![(1000, "worker2".into())];
    assert_eq!(
        list_view(&["-h", "-u", "worker?,root", "-o", "%u"], &jobs)
            .lines()
            .count(),
        2
    );
    assert_eq!(list_view(&["-h", "-u", "ali*", "-o", "%u"], &jobs), "");
    assert!(options(&["-u", "*,"]).is_err());
}

#[test]
fn the_default_listing_looks_like_slurm() {
    let text = list_view(&[], &view(jobs()));
    assert_eq!(
        text,
        "             JOBID PARTITION     NAME     USER ST       TIME  NODES NODELIST(REASON)\n\
         \x20               82      main    train    alice PD       0:00      1 (Resources)\n\
         \x20               81      main    train    alice  R       2:05      1 n1\n"
    );
    let long = list_view(&["-l"], &view(jobs()));
    let lines: Vec<&str> = long.lines().collect();
    assert_eq!(lines[0].len(), 24, "the date banner");
    assert_eq!(
        lines[1],
        "             JOBID PARTITION     NAME     USER    STATE       TIME TIME_LIMI  NODES \
         NODELIST(REASON)"
    );
    assert_eq!(
        lines[2],
        "                82      main    train    alice  PENDING       0:00   1:00:00      1 \
         (Resources)"
    );
}

#[test]
fn deadline_columns_show_both_the_time_and_the_terminal_reason() {
    let mut expired = job(84, JobState::Deadline);
    expired.reason = Reason::Deadline;
    expired.end = Some(Time::from_secs(NOW));
    let due = Time::from_secs(NOW + 3600);
    Arc::make_mut(&mut expired.spec).deadline = Some(due);
    Arc::make_mut(&mut expired.spec)
        .res
        .set_extras(|e| e.time_min = Some(purr_core::time::Span::from_mins(10)));
    let view = view(vec![expired]);
    let listed = list_view(&["-h", "-t", "DL", "-O", "MinTime:0"], &view);
    assert_eq!(listed.trim(), "10:00");
    let listed = list_view(&["-h", "-t", "DL", "-O", "Deadline:0"], &view);
    assert_eq!(listed.trim(), crate::text::timestamp(due));
    let listed = list_view(&["-h", "-t", "deadline", "-o", "%T|%t|%r"], &view);
    assert_eq!(listed, "DEADLINE|DL|DeadLine\n");
}

#[test]
fn scripts_can_poll_a_job_by_id() {
    let one = |id: u32| {
        let all = jobs().into_iter().filter(|j| j.id == JobId(id)).collect();
        list_view(&["-h", "-j", &id.to_string(), "-o", "%T"], &view(all))
    };
    assert_eq!(one(81), "RUNNING\n");
    assert_eq!(one(82), "PENDING\n");
    // A finished job is still known but no longer listed.
    assert_eq!(one(80), "");
    assert_eq!(options(&["-h", "-j80,81"]).unwrap().jobs.len(), 2);
    assert_eq!(options(&["--jobs=7_3"]).unwrap().jobs[0].to_string(), "7_3");
    assert_eq!(
        options(&["-j", "abc"]).unwrap_err(),
        Stop::Fail("squeue: error: Invalid job id: abc\n".into())
    );
    let all = options(&["-j", "-h"]).unwrap();
    assert_eq!((all.jobs.len(), all.header), (0, false));
}

#[test]
fn states_filter_on_the_base_state_or_on_a_flag() {
    let mut all = jobs();
    let mut ending = job(83, JobState::Running);
    start(&mut ending, 0, NOW - 30);
    ending.ending = Some(Ending {
        cause: EndCause::Done,
        since: Time::from_secs(NOW),
    });
    let mut requeued = job(84, JobState::Pending);
    requeued.attempt = 1;
    requeued.hold = Some(Hold::User);
    requeued.reason = Reason::JobHeldUser;
    all.extend([ending, requeued]);
    let view = view(all);
    let ids = |args: &[&str]| {
        let mut args = args.to_vec();
        args.extend(["-h", "-o", "%i:%t"]);
        list_view(&args, &view).replace('\n', " ")
    };
    assert_eq!(ids(&[]), "83:CG 82:PD 81:R 84:RH ");
    assert_eq!(ids(&["-t", "R"]), "81:R ");
    assert_eq!(ids(&["-tpd"]), "82:PD ");
    assert_eq!(ids(&["-t", "CG,requeue_hold"]), "83:CG 84:RH ");
    assert_eq!(
        ids(&["--states=PENDING,CONFIGURING,RUNNING"]),
        "82:PD 81:R "
    );
    // Compact codes sort as text, so CD comes before CG.
    assert_eq!(ids(&["-t", "all"]), "80:CD 83:CG 82:PD 81:R 84:RH ");
    let Err(Stop::Fail(text)) = options(&["-t", "foo"]) else {
        panic!("foo is no state");
    };
    assert!(text.starts_with("squeue: error: Invalid job state specified: foo\n"));
    assert!(text.ends_with("stage_out,stopped\n\n"));
}

#[test]
fn a_special_exit_has_its_own_flag_and_state_filter() {
    let mut held = job(85, JobState::Pending);
    held.attempt = 2;
    held.hold = Some(Hold::SpecialExit);
    held.reason = Reason::JobHeldUser;
    assert_eq!(crate::facts::state_list(&held), ["PENDING", "SPECIAL_EXIT"]);
    let view = view(vec![held]);
    let listed = |filter: &str| list_view(&["-ht", filter, "-o", "%i|%t|%T"], &view);
    assert_eq!(listed("SE"), "85|SE|SPECIAL_EXIT\n");
    assert_eq!(listed("special_exit"), listed("SE"));
    assert_eq!(listed("pending,requeue_hold"), "");
}

#[test]
fn waiting_array_tasks_share_a_line_unless_asked_apart() {
    let mut tasks: Vec<Job> = (0..4).map(|i| task(90, i)).collect();
    tasks[0].state = JobState::Running;
    start(&mut tasks[0], 1, NOW - 5);
    tasks[3].reason = Reason::JobArrayTaskLimit;
    let mut view = view(tasks);
    view.throttles = vec![(JobId(90), 2)];
    assert_eq!(
        list_view(&["-h", "-o", "%i|%A|%F|%K|%R"], &view),
        "90_[1-3%2]|90|90|1-3%2|(None,JobArrayTaskLimit)\n90_0|90|90|0|n2\n"
    );
    let apart = list_view(&["-h", "-r", "-o", "%i"], &view);
    assert_eq!(apart, "90_3\n90_2\n90_1\n90_0\n");
}

#[test]
fn long_format_columns_are_twenty_wide_and_named() {
    let text = list_view(
        &["-O", "JobID,Partition,State,TimeLimit:.10,Reason:0"],
        &view(jobs()),
    );
    let mut lines = text.lines();
    assert_eq!(
        lines.next(),
        Some("JOBID               PARTITION           STATE               TIME_LIMITREASON")
    );
    assert_eq!(
        lines.next(),
        Some("82                  main                PENDING                1:00:00Resources")
    );
    let options = options(&["-O", "nosuch,jobid"]).unwrap();
    assert_eq!(
        options.warnings,
        ["squeue: error: Invalid job format specification: nosuch\n"]
    );
    assert_eq!(options.layout.columns.len(), 1);
}

#[test]
fn the_inventory_formats_print_what_tools_parse() {
    let view = view(jobs());
    let out = list_view(&["-h", "-t", "RUNNING", "-o", "%i|%j|%b"], &view);
    assert_eq!(out, "81|train|N/A\n");
    let out = list_view(&["-u", "1000", "-h", "-o", "%i|%j|%T|%M|%r"], &view);
    assert_eq!(
        out,
        "82|train|PENDING|0:00|Resources\n81|train|RUNNING|2:05|None\n"
    );
    let out = list_view(
        &["-o", "%.10i %.16j %.10T %.12M %.12l %.6C %.10m %.14b %R"],
        &view,
    );
    assert_eq!(
        out.lines().nth(2),
        Some(
            "        81            train    RUNNING         2:05      1:00:00      4         8G            N/A n1"
        )
    );
}

#[test]
fn resources_dependencies_and_times_show_as_slurm_shows_them() {
    let mut held = job(70, JobState::Pending);
    held.hold = Some(Hold::User);
    held.reason = Reason::JobHeldUser;
    let mut failed = job(71, JobState::Failed);
    start(&mut failed, 1, NOW - 60);
    failed.end = Some(Time::from_secs(NOW - 30));
    failed.reason = Reason::NonZeroExitCode;
    failed.exit = Exit {
        code: 101,
        signal: 0,
    };
    let view = view(vec![held, failed]);
    let out = list_view(
        &[
            "-h",
            "-t",
            "all",
            "-o",
            "%i|%Q|%p|%R|%S|%e|%L|%M|%m|%C|%B|%E",
        ],
        &view,
    );
    let stamp = |s| TimeStyle::Standard.show(Time::from_secs(s), Time::from_secs(NOW));
    let (from, to) = (stamp(NOW - 60), stamp(NOW - 30));
    assert_eq!(
        out,
        format!(
            "71|1000000|0.00023283064371|(NonZeroExitCode)|{from}|{to}|59:30|0:30|8G|4|n2|(null)\n\
             70|0|0.00000000000000|(JobHeldUser)|N/A|N/A|1:00:00|0:00|8G|4|n/a|(null)\n"
        )
    );
    let exit = list_view(&["-h", "-t", "F", "-O", "exit_code:0|,DerivedEC:0"], &view);
    assert_eq!(exit, "101:0|0:0\n");
}

#[test]
fn filters_narrow_the_listing() {
    let mut all = jobs();
    let mut other = job(85, JobState::Pending);
    other.parts = vec![PartIdx(1), PartIdx(0)];
    Arc::make_mut(&mut other.spec).name = "Eval".into();
    Arc::make_mut(&mut other.spec).cred.uid = 0;
    Arc::make_mut(&mut other.spec).res.reservation = Some("course".into());
    all.push(other);
    let view = view(all);
    let ids = |args: &[&str]| {
        let mut args = args.to_vec();
        args.extend(["-h", "-o", "%i"]);
        list_view(&args, &view).replace('\n', " ")
    };
    assert_eq!(ids(&["-p", "debug"]), "85 ");
    assert_eq!(ids(&["-n", "eval"]), "85 ");
    assert_eq!(ids(&["-u", "root"]), "85 ");
    assert_eq!(ids(&["-w", "n1"]), "81 ");
    assert_eq!(ids(&["--running-under", "1"]), "");
    assert_eq!(ids(&["--running-over=1"]), "81 ");
    assert_eq!(ids(&["-S", "-i"]), "85 82 81 ");
    assert_eq!(ids(&["-S", "j,i"]), "85 81 82 ");
    assert_eq!(ids(&["--reservation", "r1"]), "");
    assert_eq!(ids(&["-R", "other,course"]), "85 ");
    assert_eq!(ids(&["-S", "v", "--reservation=course"]), "85 ");
    assert_eq!(ids(&["-q", "normal"]).split(' ').count(), 4);
}

#[test]
fn mistakes_end_the_command_with_slurms_words() {
    let fail = |args: &[&str]| match options(args) {
        Err(Stop::Fail(text)) => text,
        other => panic!("{args:?} gave {other:?}"),
    };
    assert_eq!(
        fail(&["--nope"]),
        "squeue: unrecognized option '--nope'\nTry \"squeue --help\" for more information\n"
    );
    assert_eq!(fail(&["foo"]), "squeue: error: Unrecognized option: foo\n");
    assert_eq!(
        fail(&["-o", "%i", "-O", "jobid"]),
        "squeue: error: -O (--Format) is incompatible with -o (--format)\n"
    );
    assert!(fail(&["-l", "-o", "%i"]).starts_with("squeue: fatal: Options -o(--format)"));
    assert_eq!(
        fail(&["-S", "?"]),
        "squeue: error: Invalid sort specification: ?\n"
    );
    let env = |name: &str| (name == "SQUEUE_FORMAT").then(|| "%i".to_owned());
    let chosen = parse(Vec::new(), &env).unwrap();
    assert_eq!(
        chosen.layout.columns.len(),
        1,
        "the environment sets the format"
    );
    let over = parse(vec!["-l".into()], &env).unwrap();
    assert!(
        over.layout.columns.len() > 1,
        "an option beats the environment"
    );
}

#[test]
fn every_column_has_a_value() {
    let view = view(jobs());
    let columns: Vec<Heading> = table::headings(COLUMNS).collect();
    assert_eq!(columns.len(), COLUMNS.split_whitespace().count(), "a typo");
    let names: Vec<&str> = columns.iter().map(|c| c.name).collect();
    let text = list_view(&["-h", "-t", "all", "-O", &names.join(":0|,")], &view);
    let first = text.lines().next().unwrap_or_default();
    let fields: Vec<&str> = first.split('|').collect();
    assert_eq!(fields.len(), columns.len());
    for (column, value) in columns.iter().zip(&fields) {
        let may_be_empty = ["ReqNodes", "ExcNodes", "NodeList"].contains(&column.name);
        assert!(
            may_be_empty || !value.is_empty(),
            "{} is empty",
            column.name
        );
    }
    let steps = list_view(&["-s", "-h"], &view);
    assert_eq!(
        steps,
        "       81.batch    batch      main    alice      2:05 n1\n"
    );
}

#[test]
fn my_own_jobs_are_told_apart() {
    let mut all = jobs();
    let mine = all.iter_mut().find(|job| job.id == JobId(81)).unwrap();
    Arc::make_mut(&mut mine.spec).cred.uid = 4242;
    let mut view = view(all);
    // It is the cluster that says who one is there, and what the others are called.
    view.me = 4242;
    view.users = vec![(1000, "zoe".into())];
    let ids = |args: &[&str]| list_view(args, &view);
    assert_eq!(ids(&["-h", "-o", "%i %u", "--notme"]), "82 zoe\n");
    assert_eq!(ids(&["-h", "-O", "JobID:0|,BatchFlag:0", "--me"]), "81|1\n");
}

#[test]
fn a_planned_start_that_has_passed_counts_as_now() {
    let mut view = view(vec![job(1, JobState::Pending), job(2, JobState::Pending)]);
    view.planned = vec![
        (JobId(1), Time::from_secs(NOW - 100)),
        (JobId(2), Time::from_secs(NOW - 50)),
    ];
    assert_eq!(list_view(&["-h", "-o", "%i"], &view), "1\n2\n");
}

#[test]
fn hidden_partitions_show_when_asked_for_by_job_partition_or_all() {
    let view = view(jobs());
    let mut config = config();
    config.partitions[0].hidden = true;
    let people = People::of(&[(1000, "alice")]);
    let listed = |args: &[&str]| {
        let options = options(args).unwrap();
        let facts = Facts {
            view: &view,
            config: Some(&config),
            people: &people,
        };
        let style = TimeStyle::Standard;
        let look = Look {
            facts,
            style: &style,
            options: &options,
            set_limit: 63,
        };
        render(&look)
    };
    let root = rustix::process::getuid().is_root();
    assert_eq!(listed(&["-h", "-o", "%i"]).is_empty(), !root);
    for asked in [["-j", "81"], ["-p", "main"]] {
        assert!(listed(&[&asked[..], &["-h", "-o", "%i"]].concat()).contains("81\n"));
    }
    assert_eq!(listed(&["-a", "-h", "-o", "%i"]), "82\n81\n");
}

#[test]
fn in_agent_mode_the_queue_is_a_line_of_json_for_each_job() {
    let env = |name: &str| (name == "PURR_AGENT").then(|| "1".to_owned());
    let lines = |args: &[&str], jobs: Vec<Job>| {
        let args = args.iter().map(|a| (*a).to_owned()).collect();
        let options = parse(args, &env).unwrap();
        let answered = (view(jobs), Some(Box::new(config())), None);
        let people = People::of(&[(1000, "alice")]);
        let out = listing(&answered, &options, &TimeStyle::Standard, &people);
        (options.agent, out.unwrap())
    };
    // Tasks of an array have a line each, as with `-r`, and only what runs or waits is listed.
    let mut all = jobs();
    all.extend([task(90, 0), task(90, 1)]);
    let (agent, text) = lines(&[], all);
    assert!(agent);
    let ids: Vec<&str> = text
        .lines()
        .map(|l| &l[..l.find(",\"name\"").unwrap()])
        .collect();
    assert_eq!(
        ids,
        [
            r#"{"schema":"purr/1","job":91,"array_job":90,"task":1"#,
            r#"{"schema":"purr/1","job":90,"array_job":90,"task":0"#,
            r#"{"schema":"purr/1","job":82"#,
            r#"{"schema":"purr/1","job":81"#,
        ]
    );
    // A format on the command line asks for Slurm's answer.
    let (agent, text) = lines(&["-h", "-o", "%i"], jobs());
    assert_eq!((agent, text.as_str()), (false, "82\n81\n"));
}
