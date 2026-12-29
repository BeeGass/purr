use super::*;

use crate::facts::fixture::{self, NOW};

fn options(line: &str) -> Result<Options, Stop> {
    let args = line.split_whitespace().map(str::to_owned).collect();
    parse(args, &|_| None)
}

fn message(line: &str) -> String {
    match options(line) {
        Err(Stop::Fail(text)) => text,
        other => panic!("{line}: {other:?}"),
    }
}

#[test]
fn ids_name_jobs_tasks_and_steps() {
    let o = options("12 13_4 14.0 15.batch --signal=KILL").unwrap();
    let got: Vec<_> = o.ids.iter().map(|i| (i.sel.to_string(), i.step)).collect();
    assert_eq!(
        got,
        [
            ("12".into(), None),
            ("13_4".into(), None),
            ("14".into(), Some(SignalScope::Step(0))),
            ("15".into(), Some(SignalScope::Batch)),
        ]
    );
    assert_eq!(o.signal, Some(9));
    assert!(!o.plain());
    assert!(options("12").unwrap().plain());
    assert!(options("-v -i 12").unwrap().plain());
}

#[test]
fn undo_names_jobs_on_one_cluster_and_never_signals_or_filters() {
    let o = options("--undo 7 9_4 -M home").unwrap();
    assert!(o.undo);
    assert_eq!(o.clusters.as_deref(), Some("home"));
    assert_eq!(o.ids, [named("7").unwrap(), named("9_4").unwrap()]);
    for bad in [
        "--undo",
        "--undo 7.3",
        "--undo --me",
        "--undo -s KILL 7",
        "--undo -b 7",
        "--undo -i 7",
        "--undo 7 -t PD",
    ] {
        assert!(message(bad).contains("--undo"), "{bad}");
    }
    let o = parse(vec!["--undo".into(), "7".into()], &|name| {
        (name == "SCANCEL_STATE").then(|| "PD".into())
    })
    .unwrap();
    assert!(o.undo && o.filters.said.is_empty());
}

#[test]
fn mistakes_are_reported_before_anything_happens() {
    assert_eq!(
        message(""),
        "scancel: error: No job identification provided\n"
    );
    assert_eq!(
        message("-v"),
        "scancel: error: No job identification provided\n"
    );
    assert_eq!(message("12 abc"), "scancel: error: Invalid job id abc\n");
    assert_eq!(message("12.x"), "scancel: error: Invalid job id 12.x\n");
    assert_eq!(
        message("-s NOPE 1"),
        "scancel: error: Unknown job signal: NOPE\n"
    );
    let state = message("-t completed");
    assert!(state.starts_with("scancel: error: Invalid job state specified: completed\n"));
    assert!(state.contains("Valid job states are PENDING, RUNNING, and SUSPENDED\n"));
}

#[test]
fn missing_things_match_nothing_and_say_so() {
    let o = options("--wckey=w 5").unwrap();
    assert!(o.filters.nothing);
    assert_eq!(o.warnings, ["--wckey=w: there are no wckeys"]);
    // Every job has a QOS, so that filter is a real one.
    assert!(!options("-q high").unwrap().filters.nothing);
}

#[test]
fn filters_pick_the_live_jobs_that_match_all_of_them() {
    let mut running = fixture::job(1, JobState::Running);
    fixture::start(&mut running, 1, NOW - 10);
    let mut pending = fixture::job(2, JobState::Pending);
    std::sync::Arc::make_mut(&mut pending.spec).qos = Some("high".into());
    let done = fixture::job(3, JobState::Completed);
    let view = fixture::view(vec![running, pending, done]);
    let pick = |line: &str| {
        let filters = options(line).unwrap().filters;
        let each = view.jobs.iter().filter(|j| filters.matches(j, &view));
        each.map(|j| j.id.0).collect::<Vec<_>>()
    };
    assert_eq!(pick("-u 1000"), [1, 2]);
    assert_eq!(pick("-u 1000 -t pending"), [2]);
    assert_eq!(pick("-n train -p main"), [1, 2]);
    assert_eq!(pick("-p debug"), [] as [u32; 0]);
    assert_eq!(pick("-w n2"), [1]);
    assert_eq!(pick("-w n1"), [] as [u32; 0]);
    assert_eq!(pick("-A nobody"), [] as [u32; 0]);
    assert_eq!(pick("-n other"), [] as [u32; 0]);
    assert_eq!(pick("-q HIGH"), [2]);
    assert_eq!(pick("-q normal"), [1]);
    assert_eq!(pick("--glob -q h?gh -p de*,ma?n --name=x[1,2],tr*"), [2]);
    assert_eq!(pick("--glob -R *"), [] as [u32; 0]);
    assert!(options("-u *").is_err());
    assert!(options("-M * 44").is_err());
    let mine = options("--glob --me --user=login[1,2],worker*").unwrap();
    assert_eq!(mine.filters.uid, Some(ME));
    assert_eq!(mine.logins, ["login1", "login2", "worker*"]);
    for bad in ["--name=tr*", "-p ma?n", "-q h*", "-w n*", "-R *", "-A *"] {
        assert!(message(bad).contains("--glob"), "{bad}");
    }
    for bad in [
        "--glob -p a,,*",
        "--glob -w n[1,]",
        "--glob --name=bad[2-1]",
    ] {
        assert!(options(bad).is_err(), "{bad}");
    }
}

#[test]
fn a_task_is_aimed_at_alone_even_when_it_bears_the_array_id() {
    let first = fixture::task(30, 0);
    let third = fixture::task(30, 2);
    assert_eq!(only(&first).to_string(), "30_0");
    assert_eq!(only(&third).to_string(), "30_2");
    let id = |word| named(word).unwrap().sel;
    assert!(covers(&id("30"), &third));
    assert!(covers(&id("30_2"), &third));
    assert!(covers(&id("32"), &third), "by its own id");
    assert!(!covers(&id("30_1"), &third));
}

#[test]
fn an_id_that_two_clusters_have_is_refused() {
    let jobs = |ids: &[u32]| {
        let jobs = ids.iter().map(|i| fixture::job(*i, JobState::Running));
        let done = fixture::job(9, JobState::Completed);
        Some(fixture::view(jobs.chain([done]).collect()))
    };
    let ids: Vec<Named> = ["1", "2", "3", "9"].map(|w| named(w).unwrap()).into();
    let got = owners(&ids, &[("alpha", jobs(&[1, 2])), ("beta", jobs(&[2, 3]))]);
    assert_eq!(got[0], Ok(Some(0)));
    assert_eq!(
        got[1],
        Err("Job 2 is on more than one cluster: alpha, beta. Name one with -M.".into())
    );
    assert_eq!(got[2], Ok(Some(1)));
    assert_eq!(got[3], Ok(None), "jobs that are over do not count");

    let got = owners(&ids, &[("alpha", jobs(&[1])), ("beta", None)]);
    let why = got[0].clone().unwrap_err();
    assert!(why.contains("beta could not be asked"), "{why}");
    assert_eq!(got[1], Ok(None));
}

#[test]
fn verbose_says_what_is_done_to_what() {
    assert_eq!(
        announce(None, SignalScope::Steps, "7"),
        "scancel: Terminating job 7"
    );
    assert_eq!(
        announce(Some(10), SignalScope::Batch, "7"),
        "scancel: Signal 10 to batch job 7"
    );
}

#[test]
fn the_environment_filters_unless_the_line_says_otherwise() {
    let env = |var: &str| match var {
        "SCANCEL_STATE" => Some("pending".to_owned()),
        "SCANCEL_FULL" => Some(String::new()),
        _ => None,
    };
    let parsed = |line: &str| {
        let args = line.split_whitespace().map(str::to_owned).collect();
        parse(args, &env).unwrap()
    };
    let o = parsed("5");
    assert_eq!(o.filters.states, [JobState::Pending]);
    assert_eq!(o.scope, SignalScope::Full);
    assert!(!o.plain(), "a filter from the environment is a filter");
    assert_eq!(parsed("-t running 5").filters.states, [JobState::Running]);
}

#[test]
fn the_question_shows_no_control_character_of_a_name() {
    let asked = question("7", "a\x1b[2J\rCancel job_id=8", "main", "");
    assert_eq!(
        asked,
        "Cancel job_id=7 name=a?[2J?Cancel job_id=8 partition=main [y/n]? "
    );
}

#[test]
fn agent_mode_asks_no_questions() {
    let env = |name: &str| (name == "PURR_AGENT").then(|| "1".to_owned());
    let parse = |args: &[&str]| parse(args.iter().map(|a| (*a).to_owned()).collect(), &env);
    assert!(parse(&["7"]).is_ok_and(|o| o.agent));
    assert!(matches!(parse(&["-i", "7"]), Err(Stop::Fail(why)) if why.contains("--interactive")));
}
