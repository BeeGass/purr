use super::*;

use purr_core::cluster::NodeAdmin;
use purr_core::ids::{NodeIdx, PartIdx};
use purr_core::job::{Exit, Hold, Reason};
use purr_core::msg::{NodeReason, NodeStatus};
use purr_core::reserve::{Period, Reservation};
use purr_core::sched::Change;
use purr_core::spec::{Constraint, Dependency, GresReq, MemReq, Per};

use crate::facts::fixture::{self, NOW};
use crate::nodes::fixture::cluster;

fn at(secs: i64) -> Time {
    Time::from_secs(NOW + secs)
}

fn explanation(start: i64, after: &[u32], changes: Vec<Change>) -> Explanation {
    Explanation {
        part: PartIdx(0),
        blocked: None,
        missing: Vec::new(),
        guest: false,
        ahead: 2,
        start: Some((at(start), vec![NodeIdx(0)])),
        after: after.iter().map(|id| JobId(*id)).collect(),
        changes,
    }
}

fn said(jobs: Vec<Job>, asked: &str, explained: Vec<(u32, Explanation)>) -> (String, i32) {
    said_with(jobs, &cluster(), asked, explained)
}

fn said_with(
    jobs: Vec<Job>,
    cluster: &ClusterView,
    asked: &str,
    explained: Vec<(u32, Explanation)>,
) -> (String, i32) {
    let view = fixture::view(jobs);
    let options = parse(asked.split_whitespace().map(str::to_owned).collect()).unwrap();
    let explained: Vec<_> = explained
        .into_iter()
        .map(|(id, e)| (JobId(id), vec![e]))
        .collect();
    let people = People::of(&[(1000, "alice")]);
    let config = (&fixture::config(), cluster);
    render(&view, config, &people, &options, &explained)
}

fn running(id: u32) -> Job {
    let mut job = fixture::job(id, JobState::Running);
    fixture::start(&mut job, 0, NOW - 100);
    job
}

#[test]
fn a_queued_job_hears_when_where_why_and_what_would_help() {
    let mut waiting = fixture::job(2, JobState::Pending);
    let res = &mut Arc::make_mut(&mut waiting.spec).res;
    res.gres = vec![GresReq {
        kind: "gpu".into(),
        model: None,
        count: 2,
        per: Per::Node,
    }];
    let changes = vec![
        Change::Limit(Span::from_secs(1234)),
        Change::Memory(MemReq::PerNode(4096)),
        Change::CpusPerTask(2),
        Change::Gres(0, 1),
    ];
    let explained = vec![(2, explanation(1500, &[1], changes))];
    let (out, status) = said(vec![running(1), waiting], "2", explained);
    let expected = [
        "Job 2 (train, alice) is waiting.\n",
        "  It waits for room in partition main.\n",
        "  2 waiting jobs are considered before it.\n",
        " (in 00:25:00) on n1, if nobody submits anything more important and every job takes \
         as long as it may.\n",
        "  That becomes possible when job 1 (train, alice) ends.\n",
        "  Any one of these would let it start now:\n",
        "    - a time limit of at most 00:20:00 (it asks for 01:00:00)\n",
        "    - at most 4G of memory per node (it asks for 8G)\n",
        "    - at most 2 CPUs for each task (it asks for 4)\n",
        "    - at most 1 gpu per node (it asks for 2)\n",
    ];
    for part in expected {
        assert!(out.contains(part), "{part:?} in\n{out}");
    }
    assert_eq!(status, 0);
}

#[test]
fn a_job_about_to_start_or_blocked_says_so() {
    let waiting = || fixture::job(2, JobState::Pending);
    let soon = explanation(0, &[1], Vec::new());
    let (out, _) = said(vec![running(1), waiting()], "2", vec![(2, soon)]);
    assert!(
        out.contains("starts as soon as job 1 (train, alice) has left.\n"),
        "{out}"
    );
    assert!(!out.contains("No single change"), "{out}");

    let mut down = explanation(0, &[], Vec::new());
    down.blocked = Some(Reason::PartitionDown);
    let (out, _) = said(vec![waiting()], "2", vec![(2, down)]);
    assert!(
        out.contains("It cannot start: partition main is down, so nothing starts there.\n"),
        "{out}"
    );

    let mut never = explanation(0, &[], Vec::new());
    never.start = None;
    let (out, _) = said(vec![waiting()], "2", vec![(2, never)]);
    assert!(out.contains("Nobody can say when it will start"), "{out}");

    let mut guest = explanation(0, &[], vec![Change::Memory(MemReq::PerNode(1000))]);
    (guest.guest, guest.start, guest.ahead) = (true, None, 0);
    let (out, _) = said(vec![waiting()], "2", vec![(2, guest)]);
    assert!(out.contains("run on what others leave idle"), "{out}");
    assert!(out.contains("at most 1000M of memory per node"), "{out}");
}

#[test]
fn a_job_hears_which_of_its_nodes_are_out_of_service() {
    let mut view = cluster();
    view.nodes[0].status = NodeStatus {
        admin: NodeAdmin::Drain,
        reason: Some(NodeReason {
            text: "broken fan".into(),
            uid: 0,
            at: at(-60),
            silent: false,
        }),
    };
    view.nodes[1].responding = false;
    let waiting = || vec![fixture::job(2, JobState::Pending)];
    let gone = |missing: &[u32], changes| {
        let mut e = explanation(0, &[], changes);
        (e.blocked, e.start) = (Some(Reason::ReqNodeNotAvail), None);
        e.missing = missing.iter().copied().map(NodeIdx).collect();
        vec![(2, e)]
    };
    let (out, _) = said_with(waiting(), &view, "2", gone(&[0, 1], Vec::new()));
    let expected = "It cannot start: nodes that it needs are out of service: \
                    n1 (drained: broken fan), n2 (not answering).\n";
    assert!(out.ends_with(expected), "{out}");

    let fewer = vec![Change::CpusPerTask(2)];
    let (out, _) = said_with(waiting(), &view, "2", gone(&[0], fewer.clone()));
    let expected = "  It cannot start: nodes that it needs are out of service: \
                    n1 (drained: broken fan).\n  \
                    Any one of these would let it start now:\n    \
                    - at most 2 CPUs for each task (it asks for 4)\n";
    assert!(out.ends_with(expected), "{out}");

    let (out, _) = said_with(waiting(), &view, "--json 2", gone(&[0], fewer));
    let out: String = out.split_whitespace().collect();
    let expected = r#""blocked":"ReqNodeNotAvail","nodes_out_of_service":[{"nodes":"n1","state":"drained","reason":"brokenfan"}],"#;
    assert!(out.contains(expected), "{out}");

    // They have come back since the controller said so.
    let (out, _) = said_with(waiting(), &cluster(), "2", gone(&[0, 1], Vec::new()));
    let expected = "It cannot start: nodes that it needs are out of service.\n";
    assert!(out.ends_with(expected), "{out}");
}

#[test]
fn holds_and_dependencies_are_told_with_the_state_of_what_they_wait_for() {
    let mut failed = fixture::job(1, JobState::Failed);
    failed.exit = Exit { code: 2, signal: 0 };
    let mut waiting = fixture::job(3, JobState::Pending);
    waiting.hold = Some(Hold::User);
    waiting.reason = Reason::JobHeldUser;
    let spec = Arc::make_mut(&mut waiting.spec);
    spec.dependency = Some(Dependency {
        all: true,
        terms: vec![
            DepTerm::AfterOk(JobId(1).into()),
            DepTerm::AfterAny(JobId(2).into()),
        ],
    });
    let (out, _) = said(vec![failed, running(2), waiting], "3", Vec::new());
    let expected = [
        "  It is held by its owner; `scontrol release 3` lets it go.\n",
        "  It waits for job 1 to end successfully, which is over: FAILED 2:0. That can no \
         longer happen.\n",
        "  It waits for job 2 to end, which is running on n1.\n",
    ];
    for part in expected {
        assert!(out.contains(part), "{part:?} in\n{out}");
    }
}

#[test]
fn what_is_over_is_told_in_one_line() {
    let mut done = fixture::job(1, JobState::Timeout);
    fixture::start(&mut done, 0, NOW - 7200);
    done.end = Some(at(-3600));
    let (out, _) = said(vec![done], "1", Vec::new());
    assert!(
        out.starts_with("Job 1 (train, alice) was ended at "),
        "{out}"
    );
    assert!(
        out.ends_with(": it reached its time limit of 01:00:00.\n"),
        "{out}"
    );
    assert_eq!(out.lines().count(), 1);
    let (out, _) = said(vec![running(5)], "5", Vec::new());
    assert!(
        out.starts_with("Job 5 (train, alice) has been running on n1 since "),
        "{out}"
    );
}

#[test]
fn an_array_speaks_for_its_waiting_tasks_and_unknown_ids_fail() {
    let tasks = vec![
        fixture::task(20, 1),
        fixture::task(20, 2),
        fixture::task(20, 3),
    ];
    let explained = vec![(21, explanation(100, &[], Vec::new()))];
    let (out, status) = said(tasks.clone(), "20 99", explained);
    assert!(
        out.starts_with("Job 20_[1-3] (train, alice) is waiting.\n"),
        "{out}"
    );
    assert!(out.contains("No single change"), "{out}");
    assert_eq!(status, 1, "99 is unknown");
    let (out, _) = said(tasks, "20_2", Vec::new());
    assert!(
        out.starts_with("Job 20_2 (train, alice) is waiting.\n"),
        "{out}"
    );
}

#[test]
fn json_carries_the_same_facts() {
    let changes = vec![Change::Tasks(1)];
    let explained = vec![(2, explanation(60, &[1], changes))];
    let waiting = fixture::job(2, JobState::Pending);
    let (out, _) = said(vec![running(1), waiting], "--json 2", explained);
    for part in [
        "\"job_id\": 2,",
        "\"state\": \"PENDING\",",
        "\"outcome\": \"\",",
        "\"jobs_ahead\": 2,",
        "\"expected_start\": 1800000060,",
        "\"after_jobs\": [\n",
        "\"change\": \"tasks\",\n",
        "\"at_most\": 1,",
        "at most 1 tasks (it asks for 1)",
    ] {
        assert!(out.contains(part), "{part:?} in\n{out}");
    }
}

#[test]
fn names_cannot_reach_the_terminal_or_fake_a_line() {
    let mut waiting = fixture::job(2, JobState::Pending);
    Arc::make_mut(&mut waiting.spec).name = "a\n  It is held\x1b[2J".into();
    let (out, _) = said(vec![waiting], "2", Vec::new());
    assert!(
        out.starts_with("Job 2 (a?  It is held?[2J, alice)"),
        "{out:?}"
    );
    assert!(!out.contains('\x1b'), "{out:?}");
}

#[test]
fn a_constraint_is_named_with_the_nodes_it_leaves() {
    let mut config = fixture::config();
    config.nodes[1].features = vec!["ib".into(), "a100".into()];
    let mut waiting = fixture::job(2, JobState::Pending);
    Arc::make_mut(&mut waiting.spec).res.constraint = Some(Constraint::Has("ib".into()));
    let view = fixture::view(vec![waiting]);
    let asked = parse(vec!["2".into()]).unwrap();
    let explained = vec![(JobId(2), vec![explanation(1500, &[], Vec::new())])];
    let (out, _) = render(
        &view,
        (&config, &cluster()),
        &People::of(&[]),
        &asked,
        &explained,
    );
    let line = "  Its --constraint=ib allows only n2 there.\n";
    assert!(out.contains(line), "{out}");
}

/// Reservation `course` on both nodes, from `from` seconds from now for two hours.
fn course(from: i64) -> Reservation {
    Reservation {
        name: "course".into(),
        period: Period {
            from: at(from),
            until: at(from + 7200),
            every: None,
        },
        nodes: vec!["n1".into(), "n2".into()],
        ..Reservation::default()
    }
}

fn with(reservations: &[Reservation]) -> ClusterView {
    ClusterView {
        reservations: reservations.to_vec(),
        ..cluster()
    }
}

/// Job 2, waiting, with a time limit of an hour.
fn queued(reservation: Option<&str>) -> Job {
    let mut job = fixture::job(2, JobState::Pending);
    Arc::make_mut(&mut job.spec).res.reservation = reservation.map(str::to_owned);
    job
}

#[test]
fn a_job_hears_about_its_reservation() {
    let told = |job: Job, reservations: &[Reservation], explained: Vec<(u32, Explanation)>| {
        said_with(vec![job], &with(reservations), "2", explained).0
    };
    let waiting = || queued(Some("course"));
    let out = told(waiting(), &[course(600)], Vec::new());
    let line = "  It waits for its reservation course, which begins at ";
    assert!(
        out.contains(line) && out.contains("(in 00:10:00).\n"),
        "{out}"
    );
    let out = told(waiting(), &[course(-600)], Vec::new());
    let line = "  It may start only in its reservation course, which lasts until ";
    assert!(out.contains(line), "{out}");
    let out = told(waiting(), &[], Vec::new());
    let line = "  Its reservation course is gone. `scontrol update JobId=2 ReservationName=` \
                takes it out of it";
    assert!(out.contains(line), "{out}");
    assert!(!out.contains("The controller gives"), "{out}");
    // Ten seconds before the end.
    let mut late = explanation(0, &[], Vec::new());
    late.start = None;
    let out = told(waiting(), &[course(-7190)], vec![(2, late)]);
    let line = "It does not start any more: too little is left of its reservation.";
    assert!(out.contains(line), "{out}");
}

#[test]
fn a_job_kept_away_by_a_reservation_hears_which() {
    let later = |from: i64| {
        let explained = vec![(2, explanation(9000, &[], Vec::new()))];
        said_with(vec![queued(None)], &with(&[course(from)]), "2", explained).0
    };
    let out = later(1800);
    let line = "  Reservation course keeps n[1-2] from it from ";
    assert!(
        out.contains(line) && out.contains("(in 00:30:00) until "),
        "{out}"
    );
    let out = later(-60);
    assert!(out.contains("keeps n[1-2] from it until "), "{out}");
    // It would be over before that one begins.
    assert!(!later(3600).contains("Reservation course"));
    // And a job that is about to start is kept from nothing.
    let soon = vec![(2, explanation(0, &[], Vec::new()))];
    let (out, _) = said_with(vec![queued(None)], &with(&[course(-60)]), "2", soon);
    assert!(!out.contains("Reservation course"), "{out}");
    let explained = vec![(2, explanation(9000, &[], Vec::new()))];
    let view = with(&[course(60)]);
    let (out, _) = said_with(vec![queued(None)], &view, "--json 2", explained);
    let json = "\"kept_away_by\": [\n        {\n          \"reservation\": \"course\",";
    assert!(out.contains("\"reservation\": \"\","), "{out}");
    assert!(out.contains(json), "{out}");
}

#[test]
fn a_limit_cut_by_a_reservation_is_said_so() {
    let mut job = running(3);
    Arc::make_mut(&mut job.spec).res.reservation = Some("course".into());
    job.uncut = Some(Span::from_mins(60));
    job.limit = Span::from_mins(30);
    let (out, _) = said(vec![job.clone()], "3", Vec::new());
    let line = "(a time limit of 00:30:00, cut from 01:00:00 because reservation course ends).";
    assert!(out.contains(line), "{out}");
    job.state = JobState::Timeout;
    job.end = Some(at(-1));
    let (out, _) = said(vec![job], "3", Vec::new());
    let line = "it reached its time limit of 00:30:00, cut from 01:00:00 because reservation \
                course ends.";
    assert!(out.contains(line), "{out}");
}
