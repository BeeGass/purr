//! What a scope allows: how many jobs, how fast, how many failures and how much, also for
//! a job that is run once more.

use super::*;
use std::collections::VecDeque;

#[test]
fn a_scope_has_only_so_many_jobs_that_are_not_over() {
    let mut w = World::new();
    let most = |jobs| Limits {
        jobs: Some(jobs),
        ..Limits::default()
    };
    w.open("a", most(3));
    w.open("a/b", most(2));
    let first = w.submit_to("a/b", batch(1));
    w.submit_to("a/b", batch(1));
    assert_eq!(w.refuse(within("a/b", batch(1))), ErrorCode::ScopeJobs);
    let two = within("a", array(2, None));
    assert_eq!(
        w.refuse(two.clone()),
        ErrorCode::ScopeJobs,
        "those of b count"
    );
    w.submit_to("a", batch(1));
    assert_eq!(w.refuse(within("a", batch(1))), ErrorCode::ScopeJobs);
    w.done(first);
    w.submit_to("a/b", batch(1));
    assert_eq!(w.refuse(two), ErrorCode::ScopeJobs);
    // A scope of the same name is another one if it is somebody else's.
    assert_eq!(
        w.ask(OTHER, Request::EndScope("a".into())),
        Reply::Refused(ApiError::new(ErrorCode::ScopeUnknown, "a"))
    );
}

#[test]
fn a_budget_counts_what_jobs_may_take_and_then_what_they_took() {
    let mut cfg = config(1);
    cfg.nodes[0].devices = vec![DeviceConfig {
        kind: "gpu".into(),
        model: None,
        file: None,
        units: 96,
        shared_as: Some("shard".into()),
    }];
    cfg.gres_types = vec!["gpu".into(), "shard".into()];
    let mut w = World::with(cfg);
    w.open(
        "a",
        Limits {
            gpu: Some(Span::from_mins(60)),
            ..Limits::default()
        },
    );
    let on = |kind: &str, count, mins| {
        let mut spec = within("a", batch(4));
        spec.limit = Some(Span::from_mins(mins));
        spec.res.gres = vec![GresReq {
            kind: kind.into(),
            model: None,
            count,
            per: Per::Node,
        }];
        spec
    };
    // Half of a card for an hour, and a quarter for another one.
    let half = w.submit(on("shard", 48, 60));
    let quarter = w.submit(on("shard", 24, 60));
    let view = w.view("a").unwrap();
    assert_eq!(view.promised, hours(0.75, 8.0));
    assert_eq!((view.pending, view.running), (0, 2));
    let refused = w.refusal(on("gpu", 1, 60));
    assert_eq!(refused.code, ErrorCode::Budget);
    let shorter = Change::Limit(Span::from_mins(15));
    assert_eq!(refused.remedies, [Remedy::Change(shorter)]);
    // One that is over counts with the time it took.
    w.wait(HOUR / 5);
    w.done(half);
    let view = w.view("a").unwrap();
    assert_eq!(
        (view.scope.spent, view.promised),
        (hours(0.1, 0.8), hours(0.25, 4.0))
    );
    assert_eq!(w.refuse(on("gpu", 1, 40)), ErrorCode::Budget);
    let test = Request::TestSubmit(Box::new(on("gpu", 1, 39)));
    let Reply::Estimate { cost, left, .. } = w.ask(USER, test) else {
        panic!("it fits");
    };
    assert_eq!(cost, hours(0.65, 2.6));
    assert_eq!(left, (Some(hours(0.65, 0.0).gpu), None));
    let whole = w.submit(on("gpu", 1, 39));
    assert_eq!(w.refuse(on("shard", 1, 1)), ErrorCode::Budget);
    // One that never ran costs nothing.
    assert_eq!(w.ask(USER, cancel(whole)), OK);
    w.done(quarter);
    let view = w.view("a").unwrap();
    assert_eq!(
        (view.scope.spent, view.promised),
        (hours(0.15, 1.6), Cost::default())
    );
    assert_eq!((view.scope.succeeded, view.scope.failed), (2, 1));
}

#[test]
fn an_exit_retry_replaces_the_promise_after_charging_the_last_attempt() {
    let mut cfg = config(1);
    cfg.params.select = crate::cluster::SelectBy::Cpu;
    cfg.params.requeue_exit = vec![42];
    let mut w = World::with(cfg);
    w.open(
        "check",
        Limits {
            cpu: Some(Span::from_secs(605)),
            ..Limits::default()
        },
    );
    let id = w.submit_to("check", batch(1));
    w.wait(4);
    w.fail(id, 42);
    assert_eq!(w.job(id).attempt, 1);
    assert_eq!(w.state(id).0, JobState::Running);
    w.wait(2);
    w.fail(id, 42);
    assert_eq!(w.job(id).attempt, 1);
    assert_eq!(w.state(id), (JobState::Failed, Reason::NonZeroExitCode));
    let view = w.view("check").unwrap();
    assert_eq!(view.scope.spent.cpu, Span::from_secs(6));
    assert_eq!(view.promised, Cost::default());
}

#[test]
fn every_automatic_retry_has_to_fit_after_charging_the_previous_attempt() {
    use crate::work::Update;
    for (end, save) in [
        (NodeEnd::Yielded, true),
        (NodeEnd::Yielded, false),
        (NodeEnd::Lost, true),
        (NodeEnd::BadNode, false),
    ] {
        let mut cfg = config(1);
        cfg.params.select = crate::cluster::SelectBy::Cpu;
        let mut w = World::with(cfg);
        w.open(
            "a",
            Limits {
                cpu: Some(Span::from_secs(605)),
                ..Limits::default()
            },
        );
        w.open("a/child", Limits::default());
        let id = w.submit_to(
            "a/child",
            JobSpec {
                save_and_yield: true,
                ..batch(1)
            },
        );
        let run = w.job(id).run();
        w.wait(6);
        if save || end == NodeEnd::Yielded {
            assert_eq!(
                w.ask(
                    USER,
                    Request::Work {
                        run,
                        update: Update::Yield
                    }
                ),
                OK
            );
            if save {
                assert_eq!(
                    w.ask(
                        USER,
                        Request::Work {
                            run,
                            update: Update::Checkpoint("saved".into())
                        }
                    ),
                    OK
                );
            }
        }
        w.restart();
        w.report(0, id, end, 0, 0);
        let state = if end == NodeEnd::Yielded {
            JobState::Preempted
        } else {
            JobState::NodeFail
        };
        assert_eq!(w.state(id).0, state, "{end:?}, saved {save}");
        assert!(w.job(id).end.is_some());
        assert_eq!(w.job(id).attempt, 0);
        let view = w.view("a").unwrap();
        assert_eq!(view.scope.spent.cpu, Span::from_secs(6));
        assert_eq!(view.promised, Cost::default());
    }
}

#[test]
fn a_job_without_a_limit_does_not_fit_into_a_budget() {
    let mut w = World::new();
    w.open(
        "a",
        Limits {
            cpu: Some(Span::from_mins(100)),
            ..Limits::default()
        },
    );
    let mut spec = within("a", batch(10));
    spec.limit = None;
    let refused = w.refusal(spec);
    let shorter = Change::Limit(Span::from_mins(10));
    assert_eq!(refused.remedies, [Remedy::Change(shorter)]);
}

#[test]
fn a_scope_submits_only_so_fast() {
    let mut w = World::new();
    let rate = |n| Limits {
        rate: Some(n),
        ..Limits::default()
    };
    w.open("a", rate(3));
    w.open("a/b", Limits::default());
    w.submit_to("a", batch(1));
    w.wait(20);
    w.submit_to("a/b", array(5, None));
    w.submit_to("a", batch(1));
    let refused = w.refusal(within("a/b", batch(1)));
    assert_eq!(refused.code, ErrorCode::Rate);
    assert_eq!(refused.remedies, [Remedy::Later(Span::from_secs(40))]);
    w.wait(40);
    w.submit_to("a", batch(1));
    assert_eq!(w.refuse(within("a", batch(1))), ErrorCode::Rate);
    // Only the last minute is remembered.
    w.wait(120);
    w.submit_to("a", batch(1));
    assert_eq!(
        w.core
            .presence
            .recent
            .values()
            .map(VecDeque::len)
            .sum::<usize>(),
        1
    );
}

#[test]
fn a_scope_stops_when_the_same_thing_fails_again_and_again() {
    let mut w = World::new();
    let stop = Limits {
        failures: Some(3),
        ..Limits::default()
    };
    w.open("a", stop);
    w.open("a/b", Limits::default());
    let run = |what: &str| JobSpec {
        argv: vec![what.into()],
        ..within("a/b", batch(16))
    };
    let fails = |w: &mut World, what: &str, code| {
        let id = w.submit(run(what));
        w.fail(id, code);
    };
    // Something else between them, or a success, starts the count again.
    for (what, code) in [("x", 1), ("x", 1), ("x", 2), ("x", 2), ("y", 2), ("y", 2)] {
        fails(&mut w, what, code);
    }
    assert_eq!(w.view("a").unwrap().scope.in_a_row, 2);
    fails(&mut w, "y", 0);
    fails(&mut w, "y", 2);
    fails(&mut w, "y", 2);
    let last = w.submit(run("y"));
    let beside = w.submit(run("y"));
    let waits = w.submit(run("y"));
    w.ask_on(7, USER, Request::Watch(waits));
    assert_eq!(w.state(waits), (JobState::Pending, Reason::Resources));
    w.said();
    w.fail(last, 2);
    assert_eq!(w.state(waits), (JobState::Pending, Reason::ScopeStopped));
    let told = Reply::Event(JobEvent::Waiting(Reason::ScopeStopped));
    assert!(w.said().contains(&Effect::Reply(ConnId(7), told)));
    let refused = w.refusal(run("z"));
    assert_eq!(refused.code, ErrorCode::ScopeStopped);
    assert!(
        refused
            .detail
            .unwrap()
            .contains(&format!("last one was job {last}"))
    );
    // What runs goes on, but not even its success lets the others start.
    assert_eq!(w.state(beside).0, JobState::Running);
    w.done(beside);
    assert_eq!(w.state(waits), (JobState::Pending, Reason::ScopeStopped));
    assert_eq!(w.refuse(run("z")), ErrorCode::ScopeStopped);
    // That is for somebody outside to decide.
    let resume = || Request::ResumeScope("a".into());
    let reply = w.ask_as(1, confined("a"), resume());
    assert_eq!(failed(&reply), Some(ErrorCode::AccessDenied));
    assert_eq!(w.ask(USER, resume()), OK);
    assert_eq!(w.state(waits).0, JobState::Running);
    w.fail(waits, 2);
    assert_eq!(w.view("a").unwrap().scope.in_a_row, 1);
}

#[test]
fn what_is_cancelled_or_lost_is_no_failure() {
    let mut w = World::new();
    w.open(
        "a",
        Limits {
            failures: Some(1),
            ..Limits::default()
        },
    );
    let id = w.submit_to("a", batch(1));
    assert_eq!(w.ask(USER, cancel(id)), OK);
    w.report(0, id, NodeEnd::Ended, 0, 15);
    let id = w.submit_to("a", within("a", srun(1)));
    w.report(0, id, NodeEnd::Lost, 0, 0);
    assert_eq!(w.state(id).0, JobState::NodeFail);
    assert_eq!(w.view("a").unwrap().scope.in_a_row, 0);
    w.wait(10);
    let id = w.submit_to("a", batch(1));
    w.report(0, id, NodeEnd::TimeLimit, 0, 0);
    assert_eq!(w.refuse(within("a", batch(1))), ErrorCode::ScopeStopped);
}

#[test]
fn programs_are_told_what_would_be_accepted() {
    let mut cfg = config(2);
    cfg.params.enforce = crate::cluster::EnforceLimits::All;
    cfg.partitions[0].max_time = Span::from_mins(30);
    let mut root = PartitionConfig::simple("root", cfg.partitions[0].nodes.clone());
    (root.root_only, root.default) = (true, false);
    cfg.partitions.push(root);
    let mut w = World::with(cfg);
    w.open("a", Limits::default());
    let changed = |change: fn(&mut JobSpec)| {
        let mut spec = within("a", batch(4));
        change(&mut spec);
        spec
    };
    let main = Remedy::Partitions(vec!["main".into()]);
    let change = Remedy::Change;
    for (spec, code, remedies) in [
        (
            changed(|s| s.res.mem = Some(MemReq::PerNode(50_000))),
            ErrorCode::Memory,
            vec![change(Change::Memory(MemReq::PerNode(49_152)))],
        ),
        (
            changed(|s| s.res.cpus_per_task = Some(40)),
            ErrorCode::NodeConfig,
            vec![change(Change::CpusPerTask(32))],
        ),
        (
            changed(|s| s.limit = Some(Span::from_mins(31))),
            ErrorCode::TimeLimit,
            vec![change(Change::Limit(Span::from_mins(30)))],
        ),
        (
            changed(|s| s.partitions = vec!["nowhere".into()]),
            ErrorCode::InvalidPartition,
            vec![main.clone()],
        ),
        (
            changed(|s| s.partitions = vec!["root".into()]),
            ErrorCode::PartitionAccess,
            vec![main],
        ),
    ] {
        let refused = w.refusal(spec.clone());
        assert_eq!((refused.code, refused.remedies), (code, remedies));
        // Nobody else pays for the search.
        let plain = w.refusal(JobSpec {
            scope: None,
            ..spec
        });
        let searched = |r: &Remedy| matches!(r, Remedy::Change(_));
        assert!(!plain.remedies.iter().any(searched));
    }
}

#[test]
fn unscoped_detailed_submissions_only_search_the_checked_partition() {
    let mut cfg = config(2);
    cfg.nodes[0].mem_mb = 7000;
    cfg.nodes[1].mem_mb = 3000;
    cfg.partitions[0].nodes = vec!["n1".into()];
    let mut other = PartitionConfig::simple("private", vec!["n0".into()]);
    other.default = false;
    other.root_only = true;
    cfg.partitions.push(other);
    let mut w = World::with(cfg);
    let mut spec = batch(1);
    spec.partitions = vec!["private".into(), "main".into()];
    spec.res.mem = Some(MemReq::PerNode(9000));
    let details = Caller {
        detailed: true,
        ..cred(USER).into()
    };
    let Reply::Refused(e) = w.ask_as(1, details, Request::Submit(Box::new(spec.clone()))) else {
        panic!("impossible request was accepted");
    };
    assert_eq!(e.code, ErrorCode::Memory);
    assert_eq!(
        e.remedies,
        [Remedy::Change(Change::Memory(MemReq::PerNode(3000)))]
    );
    assert_eq!(w.refusal(spec).remedies, []);
}

#[test]
fn nobody_gets_around_a_budget_by_running_a_job_again() {
    let mut w = World::new();
    w.open(
        "a",
        Limits {
            cpu: Some(Span::from_mins(100)),
            ..Limits::default()
        },
    );
    let again = |jobs: JobId| Request::Requeue {
        jobs: sel(jobs),
        hold: false,
        incomplete: false,
    };
    // Four CPUs for ten minutes at most.
    let id = w.submit_to("a", batch(4));
    w.wait(300);
    w.done(id);
    assert_eq!(w.ask(USER, again(id)), OK, "20 of 100 minutes are spent");
    w.wait(600);
    // It would need as much once more, and then there would be 0 left.
    assert_eq!(w.ask(USER, again(id)), OK);
    w.report(0, id, NodeEnd::Ended, 0, 15);
    assert_eq!(w.state(id).0, JobState::Running);
    assert_eq!(w.view("a").unwrap().promised, hours(0.0, 4.0 / 6.0));
    w.wait(1);
    assert_eq!(failed(&w.ask(USER, again(id))), Some(ErrorCode::Budget));
    w.done(id);
    assert_eq!(failed(&w.ask(USER, again(id))), Some(ErrorCode::Budget));
    assert_eq!(w.ask(USER, Request::EndScope("a".into())), OK);
    assert_eq!(failed(&w.ask(USER, again(id))), Some(ErrorCode::ScopeEnded));
}

#[test]
fn removing_the_last_gpu_cannot_make_a_scoped_retry_free() {
    for kind in ["shard", "mps"] {
        let mut cfg = config(1);
        cfg.gres_types = vec!["gpu".into(), kind.into()];
        cfg.nodes[0].devices = vec![DeviceConfig {
            kind: "gpu".into(),
            model: None,
            file: None,
            units: 96,
            shared_as: Some(kind.into()),
        }];
        let mut w = World::with(cfg.clone());
        w.open(
            "parent",
            Limits {
                gpu: Some(Span(66_383)),
                ..Limits::default()
            },
        );
        w.open("parent/child", Limits::default());
        let mut spec = batch(1);
        spec.limit = Some(Span::from_secs(120));
        spec.res.gres = vec![GresReq {
            kind: kind.into(),
            model: None,
            count: 47,
            per: Per::Node,
        }];
        let job = w.submit_to("parent/child", spec);
        w.wait(20);
        w.done(job);
        let again = || Request::Requeue {
            jobs: sel(job),
            hold: false,
            incomplete: false,
        };
        let before = w.view("parent").unwrap().scope.spent;
        assert_eq!(failed(&w.ask(USER, again())), Some(ErrorCode::Budget));
        for missing in [true, false] {
            let mut unpriced = cfg.clone();
            if missing {
                unpriced.nodes[0].devices.clear();
            } else {
                // The denominator is too large for a positive rate at
                // millionths-of-a-GPU precision.
                unpriced.nodes[0].devices[0].units = 1_000_001;
            }
            w.input(Input::Configured(Box::new(unpriced)));
            assert_eq!(failed(&w.ask(USER, again())), Some(ErrorCode::Gres));
            w.restart();
            assert_eq!(failed(&w.ask(USER, again())), Some(ErrorCode::Gres));
            assert_eq!(w.state(job).0, JobState::Completed);
            assert_eq!(w.job(job).attempt, 0);
            let view = w.view("parent").unwrap();
            assert_eq!(view.promised, Cost::default());
            assert_eq!(view.scope.spent, before);
        }
        w.input(Input::Configured(Box::new(cfg)));
        assert_eq!(failed(&w.ask(USER, again())), Some(ErrorCode::Budget));
    }
}

#[test]
fn a_held_share_request_without_a_rate_keeps_its_scope_gpu_budget() {
    let mut cfg = config(1);
    cfg.gres_types = vec!["gpu".into(), "shard".into(), "network".into()];
    cfg.nodes[0].devices = vec![DeviceConfig {
        kind: "gpu".into(),
        model: None,
        file: None,
        units: 96,
        shared_as: Some("shard".into()),
    }];
    cfg.nodes[0].counts = vec![crate::cluster::CountConfig {
        kind: "network".into(),
        model: None,
        count: 1,
    }];
    let mut w = World::with(cfg.clone());
    w.open(
        "budget",
        Limits {
            gpu: Some(Span::from_secs(60)),
            ..Limits::default()
        },
    );
    let with_gres = |kind: &str, count, seconds| {
        let mut spec = within("budget", batch(1));
        spec.limit = Some(Span::from_secs(seconds));
        spec.res.gres = vec![GresReq {
            kind: kind.into(),
            model: None,
            count,
            per: Per::Node,
        }];
        spec
    };
    let held = w.submit(JobSpec {
        hold: true,
        ..with_gres("shard", 48, 60)
    });
    cfg.nodes[0].devices[0].shared_as = None;
    w.input(Input::Configured(Box::new(cfg)));
    let gpu = with_gres("gpu", 1, 30);
    assert_eq!(w.refuse(gpu.clone()), ErrorCode::Budget);
    w.restart();
    assert_eq!(w.refuse(gpu.clone()), ErrorCode::Budget);
    w.submit(with_gres("network", 1, 30));
    assert_eq!(w.ask(USER, cancel(held)), OK);
    w.submit(gpu);
}

#[test]
fn a_reservation_that_cut_a_run_short_does_not_make_the_next_one_cheaper() {
    let mut w = World::new();
    let spec = ReserveSpec {
        name: Some("r".into()),
        start: Some(Time(0)),
        duration: Some(Span::from_mins(10)),
        nodes: Some(vec!["n0".into()]),
        uids: Some(vec![USER]),
        ..ReserveSpec::default()
    };
    let made = w.ask(ROOT, Request::Reserve(Box::new(spec)));
    assert_eq!(made, Reply::Reserved("r".into()));
    w.open(
        "a",
        Limits {
            cpu: Some(Span::from_mins(200)),
            ..Limits::default()
        },
    );
    // Four CPUs for thirty minutes, of which the reservation leaves ten.
    let mut long = JobSpec {
        limit: Some(Span::from_mins(30)),
        ..batch(4)
    };
    long.res.reservation = Some("r".into());
    let id = w.submit_to("a", long.clone());
    assert_eq!(w.job(id).limit, Span::from_mins(10));
    w.done(id);
    // 120 of the 200 minutes are promised to another one.
    long.hold = true;
    w.submit_to("a", long);
    // Run again it has its thirty minutes back, and there are only 80 left.
    let again = Request::Requeue {
        jobs: sel(id),
        hold: false,
        incomplete: false,
    };
    assert_eq!(failed(&w.ask(USER, again)), Some(ErrorCode::Budget));
}

#[test]
fn an_empty_gpu_budget_is_no_reason_to_refuse_a_job_without_gpus() {
    for gpu in [0, -1, i64::MIN] {
        let mut w = World::new();
        w.open(
            "a",
            Limits {
                gpu: Some(Span(gpu)),
                ..Limits::default()
            },
        );
        w.submit_to("a", batch(1));
    }
}

#[test]
fn a_quote_is_for_everything_that_a_request_takes() {
    let mut cfg = config(3);
    let gpu = DeviceConfig {
        kind: "gpu".into(),
        model: None,
        file: None,
        units: 1,
        shared_as: None,
    };
    for node in &mut cfg.nodes[..2] {
        node.devices = vec![gpu.clone(); 6];
    }
    cfg.gres_types = vec!["gpu".into()];
    let mut w = World::with(cfg);
    let quote = |w: &mut World, spec: &JobSpec| {
        let test = Request::TestSubmit(Box::new(spec.clone()));
        match w.ask(USER, test) {
            Reply::Estimate { cost, left, .. } => (cost, left),
            other => panic!("{other:?}"),
        }
    };
    // Each for ten minutes: how many CPUs, and how many GPUs.
    let changed = |change: &dyn Fn(&mut Resources)| {
        let mut spec = batch(4);
        change(&mut spec.res);
        spec
    };
    let mut table = vec![
        (changed(&|_| {}), 4, 0),
        (changed(&|r| r.ntasks = Some(3)), 12, 0),
        (changed(&|r| (r.ntasks, r.min_nodes) = (None, 2)), 8, 0),
        (
            changed(&|r| (r.ntasks, r.min_nodes, r.ntasks_per_node) = (None, 2, Some(3))),
            24,
            0,
        ),
        (changed(&|r| r.exclusive = true), 32, 0),
        (
            changed(&|r| (r.ntasks, r.min_nodes, r.exclusive) = (Some(2), 2, true)),
            64,
            0,
        ),
    ];
    for (per, count) in [(Per::Job, 2), (Per::Node, 4), (Per::Task, 12)] {
        let spec = changed(&|r| {
            (r.ntasks, r.min_nodes, r.max_nodes) = (Some(6), 2, Some(2));
            r.gres = vec![GresReq {
                kind: "gpu".into(),
                model: None,
                count: 2,
                per,
            }];
        });
        table.push((spec, 24, count));
    }
    for (spec, cpus, count) in &table {
        let sixth = |n: i32| f64::from(n) / 6.0;
        let (cost, _) = quote(&mut w, spec);
        assert_eq!(cost, hours(sixth(*count), sixth(*cpus)), "{:?}", spec.res);
    }
    // What is left is what is left everywhere around it.
    let cpu = |mins| Limits {
        cpu: Some(Span::from_mins(mins)),
        ..Limits::default()
    };
    w.open("a", cpu(50));
    w.open("a/b", cpu(90));
    w.open("a/b/c", Limits::default());
    let (_, left) = quote(&mut w, &within("a/b/c", batch(4)));
    assert_eq!(left, (None, Some(Span::from_mins(50))));
    // All tasks of an array need their share.
    assert_eq!(w.refuse(within("a", array(3, None))), ErrorCode::Budget);
    w.submit_to("a", array(2, None));
}

#[test]
fn nothing_is_run_again_in_a_scope_that_has_stopped() {
    let mut w = World::new();
    w.open(
        "a",
        Limits {
            failures: Some(1),
            ..Limits::default()
        },
    );
    let id = w.submit_to("a", batch(1));
    w.fail(id, 1);
    let again = Request::Requeue {
        jobs: sel(id),
        hold: false,
        incomplete: false,
    };
    assert_eq!(failed(&w.ask(USER, again)), Some(ErrorCode::ScopeStopped));
}

#[test]
fn a_job_that_asks_for_less_leaves_more_of_the_budget() {
    let mut w = World::new();
    w.open(
        "a",
        Limits {
            cpu: Some(Span::from_mins(20)),
            ..Limits::default()
        },
    );
    let id = w.submit_to("a", batch(2));
    assert_eq!(w.refuse(within("a", batch(1))), ErrorCode::Budget);
    let less = Request::Update {
        jobs: JobSel::job(id),
        changes: vec![JobChange::Limit(Span::from_mins(5))],
    };
    assert_eq!(w.ask(USER, less), OK);
    w.submit_to("a", batch(1));
}

#[test]
fn running_a_job_again_needs_room_among_the_jobs_of_a_scope() {
    let mut w = World::new();
    let limits = Limits {
        jobs: Some(1),
        ..Limits::default()
    };
    w.open("a", limits);
    let done = w.submit_to("a", batch(1));
    w.done(done);
    let next = w.submit_to("a", batch(1));
    let again = || Request::Requeue {
        jobs: sel(done),
        hold: false,
        incomplete: false,
    };
    assert_eq!(failed(&w.ask(USER, again())), Some(ErrorCode::ScopeJobs));
    w.done(next);
    assert_eq!(w.ask(USER, again()), OK);
}

#[test]
fn a_running_job_can_be_run_again_in_a_scope_that_is_full() {
    let mut w = World::new();
    let limits = Limits {
        jobs: Some(1),
        ..Limits::default()
    };
    w.open("a", limits);
    let id = w.submit_to("a", batch(1));
    let again = Request::Requeue {
        jobs: sel(id),
        hold: false,
        incomplete: false,
    };
    assert_eq!(w.ask(USER, again), OK);
}
