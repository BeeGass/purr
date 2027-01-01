//! Which job goes next: dependencies, arrays, several partitions and the reasons for waiting.

use super::*;

mod deferred;

#[test]
fn dependencies_decide_when_a_job_may_run() {
    let mut w = World::new();
    let a = w.submit(batch(1));
    let ok = w.submit(after(vec![DepTerm::AfterOk(a.into())]));
    let not_ok = w.submit(after(vec![DepTerm::AfterNotOk(a.into())]));
    let any = w.submit(after(vec![DepTerm::AfterAny(a.into())]));
    let started = w.submit(after(vec![DepTerm::After(a.into(), Span::from_secs(60))]));
    let picky = w.submit(JobSpec {
        kill_on_invalid_dep: Some(true),
        ..after(vec![DepTerm::AfterOk(a.into())])
    });
    for id in [ok, not_ok, any, started, picky] {
        assert_eq!(w.state(id), (JobState::Pending, Reason::Dependency));
    }
    w.wait(61);
    assert_eq!(w.state(started).0, JobState::Running);
    w.report(0, a, NodeEnd::Ended, 1, 0);
    assert_eq!(w.state(any).0, JobState::Running);
    assert_eq!(w.state(not_ok).0, JobState::Running);
    assert_eq!(
        w.state(ok),
        (JobState::Pending, Reason::DependencyNeverSatisfied)
    );
    assert_eq!(w.state(picky).0, JobState::Cancelled);

    // Long after the job was dropped from memory its result still counts.
    w.wait(1000);
    assert!(w.core.state().jobs.get(a).is_none());
    let late = w.submit(after(vec![DepTerm::AfterNotOk(a.into())]));
    assert_eq!(w.state(late).0, JobState::Running);
    assert_eq!(
        w.refuse(after(vec![DepTerm::AfterOk(JobId(5000).into())])),
        ErrorCode::Dependency
    );
}

#[test]
fn a_job_can_wait_for_one_task_of_an_array() {
    let mut w = World::new();
    let base = w.submit(array(3, None));
    let task = |task| DepJob {
        job: base,
        task: Some(task),
    };
    let second = w.job(JobId(base.0 + 1)).array.unwrap().task;
    let ok = w.submit(after(vec![DepTerm::AfterOk(task(second))]));
    let not_ok = w.submit(after(vec![DepTerm::AfterNotOk(task(second))]));
    let whole = w.submit(after(vec![DepTerm::AfterAny(base.into())]));
    w.done(base);
    assert_eq!(w.state(ok).0, JobState::Pending);
    w.done(JobId(base.0 + 1));
    assert_eq!(w.state(ok).0, JobState::Running);
    assert_eq!(
        w.state(not_ok),
        (JobState::Pending, Reason::DependencyNeverSatisfied)
    );
    assert_eq!(w.state(whole).0, JobState::Pending);
    let nothing = after(vec![DepTerm::AfterAny(task(99))]);
    assert_eq!(w.refuse(nothing), ErrorCode::Dependency);
}

#[test]
fn singleton_runs_one_job_of_a_name_at_a_time() {
    let mut w = World::new();
    let one = || after(vec![DepTerm::Singleton]);
    let (a, b, c) = (w.submit(one()), w.submit(one()), w.submit(one()));
    assert_eq!(w.state(a).0, JobState::Running);
    w.done(a);
    assert_eq!(w.state(b).0, JobState::Running);
    assert_eq!(w.state(c), (JobState::Pending, Reason::Dependency));
    w.done(b);
    assert_eq!(w.state(c).0, JobState::Running);
}

#[test]
fn arrays_run_their_tasks_within_the_throttle() {
    let mut w = World::new();
    let a = w.submit(array(5, Some(2)));
    let running = |w: &World| -> Vec<u32> {
        let jobs = w.core.state().jobs.iter();
        jobs.filter(|j| j.state == JobState::Running)
            .map(|j| j.array.unwrap().task)
            .collect()
    };
    assert_eq!(running(&w), [0, 1]);
    assert_eq!(w.state(JobId(a.0 + 2)).1, Reason::JobArrayTaskLimit);
    let after_all = w.submit(after(vec![DepTerm::AfterOk(a.into())]));
    w.done(a);
    assert_eq!(running(&w), [1, 2]);
    let throttle = Request::Update {
        jobs: JobSel::job(a),
        changes: vec![JobChange::Throttle(0)],
    };
    assert_eq!(w.ask(USER, throttle), OK);
    assert_eq!(running(&w), [1, 2, 3, 4]);
    for i in 1..4 {
        w.done(JobId(a.0 + i));
    }
    assert_eq!(w.state(after_all).1, Reason::Dependency, "one task is left");
    w.done(JobId(a.0 + 4));
    assert_eq!(w.state(after_all).0, JobState::Running);
}

#[test]
fn part_of_an_array_can_be_cancelled() {
    let mut w = World::new();
    w.submit(batch(32));
    let a = w.submit(array(6, None));
    let some = JobSel {
        job: a,
        tasks: Some(vec![TaskRange {
            first: 1,
            last: 5,
            step: 2,
        }]),
    };
    assert_eq!(some.to_string(), "2_[1-5:2]");
    let request = Request::Cancel {
        jobs: vec![some],
        signal: None,
        scope: SignalScope::Steps,
    };
    assert_eq!(w.ask(USER, request), OK);
    let left = (0..6).filter(|i| w.state(JobId(a.0 + i)).0 == JobState::Pending);
    assert_eq!(left.collect::<Vec<_>>(), [0, 2, 4]);
}

#[test]
fn a_job_for_several_partitions_waits_where_the_least_is_missing() {
    let mut cfg = config(2);
    let part = |name: &str, node: &str, tier| {
        let mut part = PartitionConfig::simple(name, vec![node.into()]);
        part.priority_tier = tier;
        part
    };
    for (tier, parts) in [(1, ["a", "b"]), (1, ["b", "a"]), (2, ["a", "b"])] {
        cfg.partitions = vec![part("a", "n0", tier), part("b", "n1", 1)];
        let mut w = World::with(cfg.clone());
        let drain = Request::UpdateNode {
            nodes: vec!["n0".into()],
            state: Some(NodeTarget::Drain),
            reason: Some("broken fan".into()),
        };
        assert_eq!(w.ask(ROOT, drain), OK);
        let on = |parts: &[&str]| JobSpec {
            partitions: parts.iter().map(|p| (*p).into()).collect(),
            ..batch(32)
        };
        let busy = w.submit(on(&["b"]));
        // One of them is broken, but in the other it is next.
        let id = w.submit(on(&parts));
        assert_eq!(
            w.state(id),
            (JobState::Pending, Reason::Resources),
            "{parts:?}"
        );
        let last = w.submit(on(&parts));
        assert_eq!(
            w.state(last),
            (JobState::Pending, Reason::Priority),
            "{parts:?}"
        );
        let gone = w.submit(on(&["a"]));
        assert_eq!(w.state(gone), (JobState::Pending, Reason::ReqNodeNotAvail));
        w.report(1, busy, NodeEnd::Ended, 0, 0);
        assert_eq!(
            w.state(last),
            (JobState::Pending, Reason::Resources),
            "{parts:?}"
        );
    }
}

#[test]
fn what_an_ending_job_holds_is_kept_for_the_first_in_the_queue() {
    let mut w = World::new();
    let old = w.submit(JobSpec {
        limit: Some(Span::from_secs(36_000)),
        ..batch(20)
    });
    let first = w.submit(batch(32));
    w.ask(USER, cancel(old));
    // It would be over long before the time limit of the job that is being cancelled.
    let late = w.submit(batch(4));
    assert_eq!(w.state(late).0, JobState::Pending);
    w.report(0, old, NodeEnd::Ended, 0, 9);
    assert_eq!(w.state(first).0, JobState::Running);
}

#[test]
fn a_waiting_job_is_explained() {
    let mut w = World::new();
    let running = w.submit(batch(20));
    let first = w.submit(batch(32));
    let mut short = batch(8);
    short.limit = Some(Span::from_secs(1200));
    let second = w.submit(short);
    let mut held = batch(1);
    held.hold = true;
    let held = w.submit(held);

    let why = |id| w.core.explain(id, Time(w.now));
    let told = &why(first)[0];
    let end = w.job(running).start.unwrap() + Span::from_secs(600);
    assert_eq!((told.ahead, &told.after[..]), (0, &[running][..]));
    assert_eq!(told.start.as_ref().unwrap().0, end);
    assert!(told.changes.contains(&Change::CpusPerTask(12)));

    let told = &why(second)[0];
    assert_eq!((told.ahead, &told.after[..]), (1, &[first][..]));
    let in_time = Change::Limit(Span::from_secs(600));
    assert_eq!(told.changes, [in_time]);
    for nothing_to_say in [running, held, JobId(99)] {
        assert_eq!(why(nothing_to_say), []);
    }
}

#[test]
fn a_job_woken_by_a_start_in_the_same_pass_starts_once() {
    let mut w = World::new();
    let first = w.submit(batch(8));
    let filler = w.submit(batch(24));
    let next = w.submit(after(vec![DepTerm::After(first.into(), Span(0))]));
    assert_eq!(w.state(next), (JobState::Pending, Reason::Resources));
    let set = |state, reason: Option<&str>| Request::UpdateNode {
        nodes: vec!["n0".into()],
        state: Some(state),
        reason: reason.map(Into::into),
    };
    w.ask(ROOT, set(NodeTarget::Drain, Some("hold everything")));
    w.ask(
        USER,
        Request::Requeue {
            jobs: sel(first),
            hold: false,
            incomplete: false,
        },
    );
    w.done(first);
    w.done(filler);
    w.said();
    // Both fit now, and one pass starts both.
    w.ask(ROOT, set(NodeTarget::Resume, None));
    assert_eq!(w.state(first).0, JobState::Running);
    assert_eq!(w.state(next).0, JobState::Running);
    assert_eq!(w.launches().len(), 2);
}

#[test]
fn a_throttle_set_later_counts_the_tasks_that_already_run() {
    let mut w = World::new();
    w.submit(batch(28));
    let a = w.submit(array(3, None));
    assert_eq!(w.state(JobId(a.0 + 1)).0, JobState::Running);
    assert_eq!(w.state(JobId(a.0 + 2)).0, JobState::Pending);
    let throttle = Request::Update {
        jobs: JobSel::job(a),
        changes: vec![JobChange::Throttle(1)],
    };
    assert_eq!(w.ask(USER, throttle), OK);
    w.done(a);
    let last = w.state(JobId(a.0 + 2));
    assert_eq!(last, (JobState::Pending, Reason::JobArrayTaskLimit));
}

#[test]
fn a_task_cannot_wait_for_its_own_array() {
    let mut w = World::new();
    w.submit(batch(32));
    let a = w.submit(array(3, None));
    let own = Request::Update {
        jobs: JobSel {
            job: a,
            tasks: Some(vec![TaskRange {
                first: 2,
                last: 2,
                step: 1,
            }]),
        },
        changes: vec![JobChange::Dependency(Some(Dependency {
            all: true,
            terms: vec![DepTerm::AfterAny(a.into())],
        }))],
    };
    assert_eq!(failed(&w.ask(USER, own)), Some(ErrorCode::Dependency));
}

#[test]
fn plans_allow_for_the_time_a_job_may_run_over_its_limit() {
    let mut cfg = config(1);
    cfg.params.over_time = Span::from_secs(120);
    let mut w = World::with(cfg);
    w.submit(batch(28));
    let big = w.submit(batch(32));
    // Ten minutes of limit and two of grace for the running job.
    let free = Time::from_secs(720);
    assert_eq!(w.core.scheduler().planned(), [(big, free)]);
}

#[test]
fn a_long_chain_of_dependencies_is_cancelled_without_running_out_of_stack() {
    let mut w = World::new();
    let first = w.submit(batch(1));
    let mut last = first;
    for _ in 0..5000 {
        last = w.submit(JobSpec {
            kill_on_invalid_dep: Some(true),
            ..after(vec![DepTerm::AfterOk(last.into())])
        });
    }
    w.report(0, first, NodeEnd::Ended, 1, 0);
    assert_eq!(w.state(last).0, JobState::Cancelled);
}

#[test]
fn a_requeued_job_of_a_name_does_not_keep_the_others_waiting() {
    let mut w = World::new();
    let one = || after(vec![DepTerm::Singleton]);
    let (a, b) = (w.submit(one()), w.submit(one()));
    let requeue = |job| Request::Requeue {
        jobs: sel(job),
        hold: false,
        incomplete: false,
    };
    w.done(a);
    assert_eq!(w.state(b).0, JobState::Running);
    // The first now waits for the second, which then goes back to the queue behind it.
    assert_eq!(w.ask(USER, requeue(a)), OK);
    assert_eq!(w.state(a), (JobState::Pending, Reason::Dependency));
    assert_eq!(w.ask(USER, requeue(b)), OK);
    w.report(0, b, NodeEnd::Ended, 0, 15);
    assert_eq!(w.state(a).0, JobState::Running);
    assert_eq!(w.state(b), (JobState::Pending, Reason::Dependency));
}

#[test]
fn a_renamed_job_no_longer_holds_back_the_jobs_of_its_old_name() {
    let mut w = World::new();
    let one = || after(vec![DepTerm::Singleton]);
    let (a, b) = (w.submit(one()), w.submit(one()));
    let rename = Request::Update {
        jobs: JobSel::job(a),
        changes: vec![JobChange::Name("other".into())],
    };
    assert_eq!(w.ask(USER, rename), OK);
    assert_eq!(w.state(a).0, JobState::Running);
    assert_eq!(w.state(b).0, JobState::Running);
}

#[test]
fn a_very_long_queue_keeps_nobody_waiting() {
    let mut w = World::with(config(300));
    let ask = |w: &mut World, spec: JobSpec| {
        let request = Input::Request {
            conn: ConnId(1),
            caller: cred(USER).into(),
            request: Request::Submit(Box::new(spec)),
        };
        w.core.handle(Time(0), request);
    };
    let with_mem = |cpus: u32, mb: u64| {
        let mut spec = batch(cpus);
        spec.res.mem = Some(MemReq::PerNode(mb));
        spec
    };
    // Every node is half full, and all of them are planned for one job in ten minutes.
    for _ in 0..300 {
        ask(&mut w, with_mem(16, 25_000));
    }
    let mut wide = batch(1);
    (wide.res.min_nodes, wide.res.ntasks) = (300, Some(300));
    wide.res.exclusive = true;
    ask(&mut w, wide);
    let wide = w.core.state().jobs.iter().last().unwrap().id;
    w.core.settle(Time(0));
    assert!(w.core.next_deadline().is_some_and(|t| t.0 > 0));
    // Every job asks for something else and would take too long for what is free until then.
    // Behind them all is one that would not.
    for i in 0..5000 {
        let mut long = with_mem(4, 20_000 - i);
        long.limit = Some(Span::from_mins(20));
        ask(&mut w, long);
    }
    ask(&mut w, batch(1));
    let last = w.core.state().jobs.iter().last().unwrap().id;
    let passes = w.core.scheduler().stats().full_passes;
    let mut turns = 1;
    w.core.settle(Time(0));
    while w.core.next_deadline() == Some(Time(0)) {
        assert_eq!(w.job(last).state, JobState::Pending);
        turns += 1;
        w.core.settle(Time(0));
    }
    assert!(turns > 1, "it took {turns}");
    assert_eq!(w.job(last).state, JobState::Running);
    assert_eq!(w.core.scheduler().stats().full_passes, passes, "it went on");
    // What becomes free goes to the front of the queue at once.
    let first = JobId(last.0 - 5000);
    let cancel = Request::Cancel {
        jobs: sel(wide),
        signal: None,
        scope: SignalScope::default(),
    };
    let request = Input::Request {
        conn: ConnId(1),
        caller: cred(USER).into(),
        request: cancel,
    };
    w.core.handle(Time(0), request);
    w.core.settle(Time(0));
    assert_eq!(w.job(first).state, JobState::Running);
}

/// The answer to a large array comes before its tasks are looked at, and nothing that happens in
/// between notices.
#[test]
fn a_large_array_is_answered_before_it_is_placed() {
    let array = |tasks| JobSpec {
        array: Some(ArraySpec {
            ranges: vec![TaskRange {
                first: 1,
                last: tasks,
                step: 1,
            }],
            max_running: Some(3),
        }),
        res: Resources {
            mem: Some(MemReq::PerNode(10)),
            ..Resources::default()
        },
        ..JobSpec::default()
    };
    let submit = |w: &mut World, tasks| {
        w.core.handle(
            Time(w.now),
            Input::Request {
                conn: ConnId(1),
                caller: cred(USER).into(),
                request: Request::Submit(Box::new(array(tasks))),
            },
        );
    };
    let mut w = World::new();
    submit(&mut w, 20);
    assert!(!w.core.has_unseen(), "a small one is not worth it");
    w.flush();
    w.said();

    submit(&mut w, 1000);
    assert!(w.core.has_unseen());
    let first = w.core.take();
    assert!(matches!(first.events[..], [Event::Submitted { .. }]));
    assert!(matches!(
        first.effects[..],
        [Effect::Reply(ConnId(1), Reply::Submitted { .. })]
    ));
    w.log.extend(first.events);
    // A bare base ID selects the entire array. Cancel task 1 only.
    let id = JobId(21);
    let task = JobSel {
        job: id,
        tasks: Some(vec![TaskRange {
            first: 1,
            last: 1,
            step: 1,
        }]),
    };
    let request = Request::Cancel {
        jobs: vec![task],
        signal: None,
        scope: SignalScope::Steps,
    };
    assert_eq!(w.ask(USER, request), OK);
    assert!(!w.core.has_unseen());
    assert_eq!(w.state(id).0, JobState::Cancelled);
    let running = |w: &World| {
        (22..=1020)
            .filter(|&i| w.state(JobId(i)).0 == JobState::Running)
            .count()
    };
    assert_eq!(running(&w), 3);
    assert_eq!(
        w.state(JobId(1020)),
        (JobState::Pending, Reason::JobArrayTaskLimit)
    );
}
