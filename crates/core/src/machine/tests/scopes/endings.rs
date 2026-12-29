//! How scopes end: their lease, the first success, somebody who ends them, and what comes
//! back to one that is over.

use super::*;

#[test]
fn a_scope_ends_with_its_lease() {
    let mut w = World::new();
    let lease = |secs| Limits {
        lease: Some(Span::from_secs(secs)),
        ..Limits::default()
    };
    w.open("a", lease(60));
    w.open("a/b", lease(30));
    let runs = w.submit_to("a/b", batch(20));
    let waits = w.submit_to("a/b", batch(20));
    let outer = w.submit_to("a", batch(2));
    // Whoever is in b is in a too.
    w.wait(20);
    w.enter(7, "a/b");
    w.wait(HOUR);
    assert_eq!((w.over("a"), w.over("a/b")), (None, None));
    assert!(w.view("a").unwrap().attended);
    w.said();
    w.input(Input::Closed(ConnId(7)));
    let gone = Time(w.now);
    assert_eq!(
        w.view("a").unwrap().expires,
        Some(gone + Span::from_secs(60))
    );
    w.wait(29);
    assert_eq!(w.over("a/b"), None);
    w.wait(1);
    assert_eq!(
        (w.over("a"), w.over("a/b")),
        (None, Some(End::LeaseExpired))
    );
    assert_eq!(w.state(waits), (JobState::Cancelled, Reason::ScopeEnded));
    assert_eq!(w.state(runs).0, JobState::Cancelled);
    assert_eq!(w.state(outer).0, JobState::Running);
    let run = w.job(runs).run();
    let cause = EndCause::ScopeEnded;
    assert!(
        w.said()
            .contains(&Effect::ToNode(NodeIdx(0), CtlMsg::End { run, cause }))
    );
    w.report(0, runs, NodeEnd::Ended, 0, 15);
    assert_eq!(w.state(runs), (JobState::Cancelled, Reason::ScopeEnded));
    // The end of a job is no sign that somebody is there.
    w.wait(29);
    w.done(outer);
    w.wait(1);
    assert_eq!(w.over("a"), Some(End::LeaseExpired));
    assert_eq!(w.refuse(within("a", batch(1))), ErrorCode::ScopeEnded);
}

#[test]
fn a_job_does_not_keep_alive_what_it_belongs_to() {
    let mut w = World::new();
    let lease = Limits {
        lease: Some(Span::from_secs(60)),
        ..Limits::default()
    };
    for path in ["a", "a/b", "a/b/c", "x"] {
        w.open(path, lease.clone());
    }
    let agent = w.submit_to("a/b", batch(1));
    let free = w.submit(batch(1));
    // An agent that is a job itself, working in scopes that it has opened, and one that belongs
    // to none.
    w.enter_from(5, "a/b/c", Some(agent));
    w.enter_from(6, "x", Some(free));
    w.wait(59);
    assert!(!w.view("a").unwrap().attended && w.view("a/b/c").unwrap().attended);
    // Somebody else's job, or one that is not known, says nothing.
    let foreign = w.submit_as(OTHER, batch(1));
    w.enter_from(7, "a", Some(foreign));
    w.wait(100);
    w.enter_from(7, "a", Some(agent));
    assert!(!w.view("a").unwrap().attended);
    w.wait(59);
    assert_eq!(
        (w.over("a"), w.over("a/b")),
        (None, Some(End::LeaseExpired))
    );
    w.wait(1);
    assert_eq!((w.over("a"), w.over("x")), (Some(End::LeaseExpired), None));
}

#[test]
fn a_lease_begins_anew_with_the_controller() {
    let mut w = World::new();
    w.open(
        "a",
        Limits {
            lease: Some(Span::from_secs(60)),
            ..Limits::default()
        },
    );
    let id = w.submit_to("a", batch(32));
    w.enter(7, "a");
    w.wait(HOUR);
    let state = w.core.state().clone();
    let cfg = w.core.config().clone();
    w.core = Core::new(cfg, state.clone(), Time(w.now));
    (w.initial, w.log) = (state, Vec::new());
    let run = w.job(id).run();
    w.hello(0, &[run], Vec::new());
    w.wait(59);
    assert_eq!(w.over("a"), None);
    assert_eq!(w.view("a").unwrap().running, 1);
    w.wait(1);
    assert_eq!(w.over("a"), Some(End::LeaseExpired));
    assert_eq!(w.state(id).0, JobState::Cancelled);
}

#[test]
fn a_scope_without_a_lease_ends_a_day_after_its_last_job() {
    let mut w = World::new();
    w.open("a", Limits::default());
    w.open("a/b", Limits::default());
    w.wait(23 * HOUR);
    let mut long = batch(1);
    long.limit = None;
    let id = w.submit_to("a", long);
    w.wait(100 * HOUR);
    assert_eq!(
        (w.over("a"), w.view("a/b")),
        (None, None),
        "b is long forgotten"
    );
    w.done(id);
    w.wait(24 * HOUR - 1);
    assert_eq!(w.over("a"), None);
    w.wait(1);
    assert_eq!(w.over("a"), Some(End::Unused));
}

#[test]
fn the_first_to_succeed_wins() {
    let mut w = World::new();
    w.open(
        "race",
        Limits {
            race: crate::scope::Race::FirstSuccess,
            ..Limits::default()
        },
    );
    w.open("race/one", Limits::default());
    let inner = w.submit_to("race/one", batch(2));
    let [loser, winner, runs] = [(); 3].map(|()| w.submit_to("race", batch(2)));
    let waits = w.submit_to("race/one", batch(32));
    let other = w.submit(batch(2));
    w.done(inner);
    w.fail(loser, 1);
    assert_eq!(w.over("race"), None, "neither of these decides it");
    w.done(winner);
    assert_eq!(w.over("race"), Some(End::Won(winner)));
    assert_eq!(w.over("race/one"), Some(End::Won(winner)));
    assert_eq!(w.state(winner).0, JobState::Completed);
    assert_eq!(w.state(waits), (JobState::Cancelled, Reason::ScopeEnded));
    // Another one that succeeds before it hears of that has not won.
    w.done(runs);
    assert_eq!(w.state(runs), (JobState::Cancelled, Reason::ScopeEnded));
    assert_eq!(w.state(other).0, JobState::Running);
    let refused = w.refusal(within("race/one", batch(1)));
    assert!(
        refused
            .detail
            .unwrap()
            .contains(&format!("job {winner} was the first"))
    );
}

#[test]
fn a_name_is_free_again_when_the_scope_is_forgotten() {
    let mut w = World::new();
    w.open("a", Limits::default());
    w.open("a/b", Limits::default());
    let id = w.submit_to("a/b", batch(2));
    // Opening it once more changes nothing.
    w.open(
        "a",
        Limits {
            jobs: Some(0),
            ..Limits::default()
        },
    );
    assert_eq!(w.view("a").unwrap().scope.limits.jobs, None);
    assert_eq!(w.ask(USER, Request::EndScope("a".into())), OK);
    assert_eq!(w.over("a/b"), Some(End::Stopped(USER)));
    let refused = |w: &mut World, path: &str| failed(&w.try_open(path, Limits::default()));
    assert_eq!(refused(&mut w, "a"), Some(ErrorCode::ScopeEnded));
    assert_eq!(refused(&mut w, "a/c"), Some(ErrorCode::ScopeEnded));
    // Its last job has yet to be gone.
    w.wait(HOUR);
    assert!(w.view("a").is_some());
    w.report(0, id, NodeEnd::Ended, 0, 15);
    w.wait(300);
    assert_eq!((w.view("a"), w.view("a/b")), (None, None));
    assert_eq!(refused(&mut w, "a/b"), Some(ErrorCode::ScopeUnknown));
    w.open("a", Limits::default());
}

#[test]
fn what_is_on_its_way_back_to_the_queue_ends_with_its_scope() {
    let mut w = World::new();
    w.open("a", Limits::default());
    let id = w.submit_to("a", batch(1));
    let requeue = Request::Requeue {
        jobs: sel(id),
        hold: false,
        incomplete: false,
    };
    assert_eq!(w.ask(USER, requeue), OK);
    assert_eq!(w.ask(USER, Request::EndScope("a".into())), OK);
    w.report(0, id, NodeEnd::Ended, 0, 15);
    assert_eq!(w.state(id), (JobState::Cancelled, Reason::ScopeEnded));
}

#[test]
fn nothing_comes_back_to_a_scope_that_is_over() {
    for first in [0, 1] {
        let mut cfg = config(2);
        cfg.partitions[0].sharing.spare = true;
        let mut w = World::with(cfg);
        w.open("a", Limits::default());
        let mut spec = batch(1);
        (spec.res.min_nodes, spec.res.max_nodes, spec.res.ntasks) = (2, Some(2), Some(2));
        let id = w.submit_to("a", spec);
        let nodes = &w.job(id).alloc.as_ref().unwrap().nodes;
        let nodes = [nodes[0].node.0, nodes[1].node.0];
        // A node needs its memory back, and the scope ends before the job is off the other.
        w.report(nodes[first], id, NodeEnd::Yielded, 0, 15);
        assert_eq!(w.ask(USER, Request::EndScope("a".into())), OK);
        w.report(nodes[1 - first], id, NodeEnd::Ended, 0, 15);
        assert_eq!(
            w.state(id),
            (JobState::Cancelled, Reason::ScopeEnded),
            "{first}"
        );
    }
}

#[test]
fn a_job_that_may_run_again_after_all_does_not_come_back_to_a_scope_that_is_over() {
    for allowed_before in [false, true] {
        let mut w = World::new();
        w.open("a", Limits::default());
        let once = JobSpec {
            requeue: Some(false),
            ..batch(1)
        };
        let id = w.submit_to("a", once);
        let down = Request::UpdateNode {
            nodes: vec!["n0".into()],
            state: Some(NodeTarget::Down),
            reason: Some("broken".into()),
        };
        assert_eq!(w.ask(ROOT, down), OK);
        let allow = Request::Update {
            jobs: JobSel::job(id),
            changes: vec![JobChange::Requeue(true)],
        };
        let end = Request::EndScope("a".into());
        let (first, second) = if allowed_before {
            (allow, end)
        } else {
            (end, allow)
        };
        assert_eq!(w.ask(USER, first), OK);
        assert_eq!(w.ask(USER, second), OK);
        w.report(0, id, NodeEnd::Ended, 0, 15);
        assert_eq!(w.state(id), (JobState::Cancelled, Reason::ScopeEnded));
    }
}

#[test]
fn a_job_is_not_run_again_in_another_scope_of_the_same_name() {
    let mut cfg = config(1);
    // Finished jobs are kept. Even at zero, a new scope cannot have a
    // token issue second in common with the previous lifetime.
    cfg.params.min_job_age = Span(0);
    let mut w = World::with(cfg);
    w.open("a", Limits::default());
    let id = w.submit_to("a", batch(1));
    w.done(id);
    assert_eq!(w.ask(USER, Request::EndScope("a".into())), OK);
    assert_eq!(
        failed(&w.try_open("a", Limits::default())),
        Some(ErrorCode::ScopeEnded)
    );
    w.wait(1);
    assert!(w.view("a").is_none());
    w.open("a", Limits::default());
    let again = Request::Requeue {
        jobs: sel(id),
        hold: false,
        incomplete: false,
    };
    assert_eq!(failed(&w.ask(USER, again)), Some(ErrorCode::ScopeEnded));
}

#[test]
fn a_failure_in_a_scope_that_is_over_still_stops_the_one_around_it() {
    let mut w = World::with(config(2));
    let limits = Limits {
        failures: Some(1),
        ..Limits::default()
    };
    w.open("a", limits);
    w.open("a/b", Limits::default());
    let both = || {
        let mut spec = batch(32);
        (spec.res.min_nodes, spec.res.max_nodes, spec.res.ntasks) = (2, Some(2), Some(2));
        spec
    };
    let failing = w.submit_to("a/b", both());
    let waiting = w.submit_to("a", both());
    let nodes = &w.job(failing).alloc.as_ref().unwrap().nodes;
    let nodes = [nodes[0].node.0, nodes[1].node.0];
    // The script fails, and its scope ends before the other node is done with it.
    w.report(nodes[0], failing, NodeEnd::Ended, 3, 0);
    assert_eq!(w.ask(USER, Request::EndScope("a/b".into())), OK);
    w.report(nodes[1], failing, NodeEnd::Ended, 0, 9);
    assert_eq!(w.state(failing).0, JobState::Failed);
    assert_eq!(w.state(waiting), (JobState::Pending, Reason::ScopeStopped));
}

#[test]
fn a_winner_cancels_a_stopped_subtree_without_repeating_its_stop() {
    let mut w = World::new();
    w.open(
        "race",
        Limits {
            race: crate::scope::Race::FirstSuccess,
            ..Limits::default()
        },
    );
    w.open(
        "race/child",
        Limits {
            failures: Some(1),
            ..Limits::default()
        },
    );
    let winner = w.submit_to("race", batch(16));
    let failed = w.submit_to("race/child", batch(16));
    let losers = (0..32)
        .map(|i| {
            let id = w.submit_to("race/child", batch(32));
            w.ask_on(300 + i, USER, Request::Watch(id));
            id
        })
        .collect::<Vec<_>>();
    w.said();
    w.fail(failed, 1);
    let stops = |effects: &[Effect]| {
        effects
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    Effect::Reply(_, Reply::Event(JobEvent::Waiting(Reason::ScopeStopped)))
                )
            })
            .count()
    };
    assert_eq!(stops(&w.said()), losers.len());
    w.done(winner);
    let effects = w.said();
    assert_eq!(stops(&effects), 0);
    for id in losers {
        assert_eq!(w.state(id), (JobState::Cancelled, Reason::ScopeEnded));
        assert_eq!(
            effects
                .iter()
                .filter(|e| matches!(e, Effect::History(job) if job.id == id))
                .count(),
            1
        );
    }
}

#[test]
fn whoever_is_on_the_way_out_does_not_succeed_after_the_winner() {
    let mut w = World::new();
    let limits = Limits {
        race: crate::scope::Race::FirstSuccess,
        ..Limits::default()
    };
    w.open("a", limits);
    let spec = JobSpec {
        tied: true,
        ..within("a", batch(1))
    };
    let late = match w.ask_on(5, USER, Request::Submit(Box::new(spec))) {
        Reply::Submitted { job, .. } => job,
        other => panic!("{other:?}"),
    };
    let first = w.submit_to("a", batch(1));
    w.input(Input::Closed(ConnId(5)));
    w.done(first);
    assert_eq!(w.over("a"), Some(End::Won(first)));
    // It was over before the order to end it arrived.
    w.done(late);
    assert_eq!(w.state(late), (JobState::Cancelled, Reason::ScopeEnded));
}

#[test]
fn nobody_wins_a_scope_that_is_over() {
    let mut w = World::with(config(2));
    let limits = Limits {
        race: crate::scope::Race::FirstSuccess,
        ..Limits::default()
    };
    w.open("a", limits);
    let mut spec = batch(1);
    (spec.res.min_nodes, spec.res.max_nodes, spec.res.ntasks) = (2, Some(2), Some(2));
    let id = w.submit_to("a", spec);
    let nodes = &w.job(id).alloc.as_ref().unwrap().nodes;
    let nodes = [nodes[0].node.0, nodes[1].node.0];
    // The script has succeeded, but the other node is not done with it when the scope ends.
    w.report(nodes[0], id, NodeEnd::Ended, 0, 0);
    assert_eq!(w.ask(USER, Request::EndScope("a".into())), OK);
    w.report(nodes[1], id, NodeEnd::Ended, 0, 9);
    assert_eq!(w.state(id).0, JobState::Completed);
    assert_eq!(w.over("a"), Some(End::Stopped(USER)));
}
