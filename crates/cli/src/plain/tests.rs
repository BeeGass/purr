use purr_core::hostlist;
use purr_core::ids::JobId;
use purr_core::job::{Exit, Hold, Job, JobState, Reason};
use purr_core::msg::JobSel;
use purr_core::time::Time;

use super::exit_status;
use super::lists::{Wanted, chosen, render_history, render_queue, wanted};
use super::service::meant;
use super::start::{OPTIONS, named, read};
use crate::Stop;
use crate::args::Args;
use crate::facts::fixture::{self, NOW};
use crate::facts::{Facts, People};
use crate::launch::{Cmd, Key};
use crate::nodes::fixture::cluster;

fn words(line: &str) -> Vec<String> {
    line.split_whitespace().map(str::to_owned).collect()
}

type Typed = (Vec<(Key, String)>, Vec<String>);

/// What `purr run` makes of a command line: options of `srun`, and the command.
fn typed(line: &str) -> Result<Typed, String> {
    let read = Args::before_command("purr run", OPTIONS, "help", words(line))
        .and_then(|args| read(Cmd::Run, &args));
    match read {
        Ok(call) => {
            let given = call.typed.into_iter();
            let given = given.map(|(key, value)| (key, value.unwrap_or_default()));
            Ok((given.collect(), call.command))
        }
        Err(Stop::Fail(why) | Stop::Print(why)) => Err(why),
    }
}

fn value(line: &str, key: Key) -> Option<String> {
    let (given, _) = typed(line).unwrap();
    given.into_iter().find(|g| g.0 == key).map(|g| g.1)
}

const NEEDS: &str = "--cpus 4 --mem 8G --time 1h30m";

#[test]
fn only_batch_can_request_a_checkpoint_in_the_plain_commands() {
    let line = format!("{NEEDS} --save-and-yield --stall-after 10m train");
    assert!(typed(&line).unwrap_err().contains("purr batch"));
    let args = Args::before_command("purr batch", OPTIONS, "help", words(&line)).unwrap();
    let call = read(Cmd::Batch, &args).unwrap();
    assert!(call.typed.contains(&(Key::SaveAndYield, None)));
    assert!(call.typed.contains(&(Key::StallAfter, Some("10m".into()))));
}

#[test]
fn plain_capacity_options_reach_both_launchers() {
    let options = "--power-watts=300 --io-mibps=80 --network-mbps=100";
    for cmd in [Cmd::Run, Cmd::Batch] {
        let args = Args::before_command(
            cmd.name(),
            OPTIONS,
            "help",
            words(&format!("{NEEDS} {options} true")),
        )
        .unwrap();
        let call = read(cmd, &args).unwrap();
        for (key, n) in [
            (Key::PowerWatts, "300"),
            (Key::IoMibps, "80"),
            (Key::NetworkMbps, "100"),
        ] {
            assert!(call.typed.contains(&(key, Some(n.to_owned()))));
        }
    }
    for bad in [
        "--power-watts=0",
        "--io-mibps=abc",
        "--network-mbps=4294967296",
    ] {
        assert!(typed(&format!("{NEEDS} {bad} true")).is_err());
    }
}

#[test]
fn options_become_those_of_srun() {
    let (given, command) = typed(&format!("{NEEDS} -- pytest -x --time 3 tests")).unwrap();
    // What stands behind the command belongs to it, with or without the dashes.
    assert_eq!(command, words("pytest -x --time 3 tests"));
    let given: Vec<(Key, &str)> = given.iter().map(|(k, v)| (*k, v.as_str())).collect();
    assert_eq!(
        given,
        [
            (Key::Nodes, "1"),
            (Key::Ntasks, "1"),
            (Key::CpusPerTask, "4"),
            (Key::Mem, "8G"),
            (Key::Time, "1h30m"),
            (Key::JobName, "pytest"),
        ]
    );
    let with = |more: &str, key| value(&format!("{NEEDS} {more} make --gpu"), key);
    assert_eq!(with("", Key::Gpus), None);
    assert_eq!(with("--gpu", Key::Gpus).unwrap(), "1");
    assert_eq!(with("--gpus=2", Key::Gpus).unwrap(), "2");
    assert_eq!(with("--gpus a100:2", Key::Gpus).unwrap(), "a100:2");
    assert_eq!(with("--shards 24", Key::Gres).unwrap(), "shard:24");
    assert_eq!(with("--begin now+2h", Key::Begin).unwrap(), "now+2h");
    assert_eq!(with("--deadline now+3h", Key::Deadline).unwrap(), "now+3h");
    assert_eq!(with("--time-min 5m", Key::TimeMin).unwrap(), "5m");
    assert_eq!(with("-p gpu", Key::Partition).unwrap(), "gpu");
    assert_eq!(with("-M west", Key::Clusters).unwrap(), "west");
    assert_eq!(with("--name nightly", Key::JobName).unwrap(), "nightly");
    assert_eq!(
        with("--after 12,15_3", Key::Dependency).unwrap(),
        "afterok:12:15_3"
    );
    assert_eq!(with("--after 12", Key::KillOnInvalidDep).unwrap(), "yes");
    assert_eq!(
        with("--after 12_[0-6:2,9],15", Key::Dependency).unwrap(),
        "afterok:12_[0-6:2,9]:15"
    );
    assert_eq!(
        value("-c2 -m512M -t 2-12:00:00 make", Key::Time).unwrap(),
        "2-12:00:00"
    );
}

#[test]
fn a_job_has_to_say_what_it_needs_and_in_which_unit() {
    let why = |line: &str| typed(line).unwrap_err();
    assert!(why("--cpus 4 make").contains("Missing: --mem, --time\n"));
    assert!(why(NEEDS).contains("A command is missing"));
    assert!(why("--cpus 4 --mem 16 --time 1h make").contains("--mem 16 needs a unit"));
    assert!(why("--cpus 4 --mem 16G --time 90 make").contains("--time 90 needs a unit"));
    for wrong in [
        "--cpus 0",
        "--cpus two",
        "--mem lots",
        "--mem 0G",
        "--time soon",
        "--gpus 0",
        "--shards -1",
        "--gpu --shards 4",
        "--begin whenever",
        "--after yesterday",
        "--after 1:2,x",
        "--after 12_[1-3]?15",
        "--nodes 2",
    ] {
        assert!(typed(&format!("{NEEDS} {wrong} make")).is_err(), "{wrong}");
    }
    assert_eq!(why("--help"), "help");
}

#[test]
fn a_job_is_called_after_what_it_is_there_for() {
    for (command, name) in [
        ("make -j8", "make"),
        ("./try.sh a=1", "try.sh"),
        ("/usr/bin/python3 train.py --lr 3", "train.py"),
        ("python3.13 -m pytest tests", "pytest"),
        ("env SEED=1 A=2 .venv/bin/python -u src/eval.py", "eval.py"),
        ("uv run pytest tests/", "pytest"),
        ("uv run --extra cuda13 python train.py", "train.py"),
        ("uv run --frozen --with=x pytest", "pytest"),
        ("bash scripts/night.sh now", "night.sh"),
        ("bash", "bash"),
        ("nice -n 5 env", "env"),
        ("sleep infinity", "sleep"),
    ] {
        assert_eq!(named(&words(command)), name, "{command}");
    }
    let script = ["bash", "-c", "cd x && make"].map(str::to_owned);
    assert_eq!(named(&script), "bash");
}

#[test]
fn the_exit_status_says_how_a_job_ended() {
    let ended = |state, code, signal| {
        let mut job = fixture::job(1, state);
        job.exit = Exit { code, signal };
        exit_status(&job)
    };
    assert_eq!(ended(JobState::Completed, 0, 0), 0);
    assert_eq!(ended(JobState::Failed, 3, 0), 3);
    assert_eq!(ended(JobState::Failed, 0, 11), 139);
    // Whatever the script returned when it was told to stop.
    assert_eq!(ended(JobState::Timeout, 0, 0), 124);
    assert_eq!(ended(JobState::Timeout, 1, 0), 124);
    assert_eq!(ended(JobState::OutOfMemory, 0, 125), 137);
    assert_eq!(ended(JobState::Cancelled, 0, 0), 143);
    assert_eq!(ended(JobState::NodeFail, 0, 0), 1);
}

fn running(id: u32, since: i64) -> Job {
    let mut job = fixture::job(id, JobState::Running);
    fixture::start(&mut job, 0, NOW - since);
    job
}

fn waiting(id: u32, reason: Reason) -> Job {
    let mut job = fixture::job(id, JobState::Pending);
    job.reason = reason;
    job
}

#[test]
fn the_queue_is_in_the_order_of_turns() {
    let mut held = waiting(3, Reason::JobHeldUser);
    held.hold = Some(Hold::User);
    let mut first = waiting(6, Reason::Resources);
    first.priority += 10;
    let mut over = running(7, 500);
    over.state = JobState::Completed;
    over.active = purr_core::bits::BitSet::new();
    let mut view = fixture::view(vec![
        running(1, 60),
        waiting(2, Reason::Priority),
        held,
        waiting(4, Reason::Dependency),
        running(5, 3700),
        first,
        over,
    ]);
    view.planned = vec![(JobId(6), Time::from_secs(NOW + 7470))];
    let people = People::of(&[(1000, "alice")]);
    let facts = Facts {
        view: &view,
        config: Some(&fixture::config()),
        people: &people,
    };
    let shown = render_queue(&facts);
    let rows: Vec<Vec<&str>> = shown
        .lines()
        .map(|l| l.split_whitespace().collect())
        .collect();
    let ids: Vec<&str> = rows[1..].iter().map(|r| r[0]).collect();
    assert_eq!(ids, ["5", "1", "6", "2", "4", "3"], "{shown}");
    let last = |id: &str| {
        let row = shown
            .lines()
            .find(|l| l.split_whitespace().next() == Some(id));
        row.unwrap().rsplit("  ").next().unwrap()
    };
    assert_eq!(last("6"), "(Resources) within 2h5m");
    assert_eq!(last("2"), "(Priority)");
    assert_eq!(last("3"), "(JobHeldUser)");
    assert_eq!(last("5"), "n1");
    assert!(!rows[0].contains(&"USER"), "they are all one's own");

    view.me = 7;
    let facts = Facts {
        view: &view,
        config: None,
        people: &people,
    };
    let shown = render_queue(&facts);
    let row = shown.lines().nth(1).unwrap();
    assert!(row.contains(" alice "), "{shown}");
}

#[test]
fn an_empty_queue_says_so() {
    let view = fixture::view(Vec::new());
    let facts = Facts {
        view: &view,
        config: None,
        people: &People::of(&[]),
    };
    assert_eq!(render_queue(&facts), "Nothing runs and nothing waits.\n");
    assert_eq!(render_history(&facts, &[]), "There are no such jobs.\n");
}

#[test]
fn history_shows_the_latest_last() {
    let ended = |id: u32, state, ago: i64| {
        let mut job = running(id, 7200);
        job.state = state;
        job.end = Some(Time::from_secs(NOW - ago));
        job.active = purr_core::bits::BitSet::new();
        job
    };
    let view = fixture::view(vec![
        ended(1, JobState::Completed, 100),
        ended(2, JobState::Failed, 300),
        ended(3, JobState::Cancelled, 200),
        running(4, 60),
    ]);
    let args = |line: &str| {
        Args::read(
            "purr history",
            "count=n failed: name= since=S",
            words(line),
            &[],
        )
    };
    let ids = |line: &str| {
        let wanted = wanted(&args(line).unwrap(), Time::from_secs(NOW)).unwrap();
        let jobs = chosen(&view, &wanted);
        jobs.iter().map(|j| j.id.0).collect::<Vec<_>>()
    };
    assert_eq!(ids(""), [2, 3, 1]);
    assert_eq!(ids("-n 2"), [3, 1]);
    // Whoever cancelled a job knows; that is no failure.
    assert_eq!(ids("--failed"), [2]);
    assert_eq!(ids("--name TRA"), [2, 3, 1]);
    assert_eq!(ids("--name eval"), [0; 0]);
    let read = |line: &str| wanted(&args(line).unwrap(), Time::from_secs(NOW));
    assert!(read("-n few").is_err() && read("--since once").is_err());
    let week = Time::from_secs(NOW - 7 * 86_400);
    let expected = Wanted {
        count: 20,
        name: None,
        failed: false,
        since: week,
    };
    assert_eq!(read("").unwrap(), expected);
}

#[test]
fn off_means_this_machine_or_the_ones_named() {
    let view = cluster();
    let names = |named: &str, here: Option<&str>, host: &str| {
        let nodes = meant(&view, &words(named), here, host);
        nodes.map(|n| n.iter().map(|n| n.config.name.clone()).collect::<Vec<_>>())
    };
    assert_eq!(names("", Some("n2"), "elsewhere").unwrap(), ["n2"]);
    assert_eq!(names("", None, "N1.example.org").unwrap(), ["n1"]);
    assert!(names("", None, "login").is_err());
    assert_eq!(
        names("n[1-2]", Some("n2"), "n2").unwrap(),
        hostlist::expand("n[1-2]").unwrap()
    );
    assert_eq!(
        names("n1 n9", None, "n1").unwrap_err(),
        "There is no node n9"
    );
}

#[test]
fn jobs_are_named_by_their_ids() {
    let read = |line: &str| {
        let args = Args::read("purr wait", "", words(line), &[]).unwrap();
        super::jobs("purr wait", &args)
    };
    let ids = |line: &str| {
        read(line)
            .unwrap()
            .iter()
            .map(JobSel::to_string)
            .collect::<Vec<_>>()
    };
    assert_eq!(ids("1,2 3_4"), ["1", "2", "3_4"]);
    assert_eq!(ids("1,2_[1-3,7],8"), ["1", "2_[1-3,7]", "8"]);
    assert!(read("1,,8").is_err());
    assert!(read("").is_err() && read("a").is_err());
}
