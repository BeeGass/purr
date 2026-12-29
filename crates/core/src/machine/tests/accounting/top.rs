//! Job reordering is one transaction, including implicit displaced jobs.

use super::*;

fn top(ids: &[JobId]) -> Request {
    Request::Top(ids.iter().copied().map(JobSel::job).collect())
}

fn score(w: &World, id: JobId) -> (u32, i32) {
    let j = w.job(id);
    (j.priority, j.spec.nice)
}

#[test]
fn modify_hook_requires_atomic_authorization_before_any_nice_change() {
    let mut cfg = config(1);
    cfg.params.plugins.push(crate::plugin::Plugin {
        hooks: vec![crate::plugin::Hook::Modify],
        ..Default::default()
    });
    let mut w = World::with(cfg);
    w.submit(batch(32));
    let a = w.submit(batch(32));
    let b = w.submit(batch(32));
    assert_eq!(failed(&w.ask(ROOT, top(&[b]))), Some(ErrorCode::Rejected));
    assert_eq!(score(&w, a), score(&w, b));
}

#[test]
fn ordered_ties_survive_restart_without_touching_a_hold_or_fixed_priority() {
    let mut w = World::new();
    let block = w.submit(batch(32));
    let a = w.submit(batch(32));
    let b = w.submit(batch(32));
    let c = w.submit(batch(32));
    let held = w.submit(JobSpec {
        hold: true,
        ..batch(32)
    });
    let fixed = w.submit(batch(32));
    assert_eq!(
        w.ask(
            ROOT,
            Request::Update {
                jobs: JobSel::job(fixed),
                changes: vec![JobChange::Priority(91)]
            }
        ),
        OK
    );
    assert_eq!(
        failed(&w.ask(USER, top(&[c, b]))),
        Some(ErrorCode::AccessDenied)
    );
    let state = w.log.len();
    for id in [held, fixed, block, JobId(999)] {
        assert!(failed(&w.ask(ROOT, top(&[c, id]))).is_some());
    }
    assert!(failed(&w.ask(ROOT, top(&[a, a]))).is_some());
    assert_eq!(w.log.len(), state);
    assert_eq!(w.ask(ROOT, top(&[c, b])), OK);
    let before = w.log.len();
    assert_eq!(w.ask(ROOT, top(&[c, b])), OK);
    assert_eq!(before, w.log.len());
    w.restart();
    assert_eq!(
        [c, b, a].map(|j| score(&w, j)),
        [(1_000_000, 0), (999_999, 1), (999_998, 2)]
    );
    assert!(w.job(held).hold.is_some());
    assert!(w.job(fixed).priority_fixed);
    assert_eq!(score(&w, fixed), (91, 0));
    w.done(block);
    for id in [c, b, a] {
        assert_eq!(w.job(id).state, JobState::Running);
        w.done(id);
    }
}

#[test]
fn enabled_owner_reorders_only_matching_jobs_and_keeps_usage_and_priority_budget() {
    let mut cfg = config(1);
    cfg.params.enable_user_top = true;
    cfg.params.accounting.enforce.qos = true;
    let mut w = World::accounted_by(cfg);
    w.administer(Op::AddQos {
        names: vec!["fast".into()],
        settings: Settings::default(),
    });
    w.modify(
        Entity::User,
        "alice",
        Settings {
            qos: vec![(ListOp::Add, vec!["fast".into()])],
            ..Settings::default()
        },
    );
    let block = w.submit_of(ALICE, batch(32));
    let first = w.submit_of(ALICE, batch(32));
    let other = w.submit_of(BOB, batch(32));
    let second = w.submit_of(
        ALICE,
        JobSpec {
            nice: 100,
            ..batch(32)
        },
    );
    w.wait(3);
    let different_qos = w.submit_of(
        ALICE,
        JobSpec {
            qos: Some("fast".into()),
            ..batch(32)
        },
    );
    assert_eq!(w.job(different_qos).spec.qos.as_deref(), Some("fast"));
    assert_eq!(
        failed(&w.ask_as(1, named(ALICE), top(&[second, different_qos]))),
        Some(ErrorCode::Invalid)
    );
    let accounting = w.core.accounts_view();
    let balance = w.core.state().credits.clone();
    let before = [first, second].map(|id| score(&w, id));
    assert_eq!(
        failed(&w.ask_as(1, named(ALICE), top(&[second, other]))),
        Some(ErrorCode::AccessDenied)
    );
    assert_eq!(w.ask_as(1, named(ALICE), top(&[second])), OK);
    let after = [second, first].map(|id| score(&w, id));
    assert_eq!(after, [(1_000_000, 0), (999_899, 101)]);
    assert!(after.iter().zip(before).all(|(new, old)| new.0 <= old.0));
    assert!(after.iter().map(|p| p.1).sum::<i32>() >= before.iter().map(|p| p.1).sum::<i32>());
    assert_eq!(w.core.accounts_view(), accounting);
    assert_eq!(score(&w, different_qos), (1_000_000, 0));
    assert_eq!(w.core.state().credits, balance);
    w.restart();
    assert_eq!(w.used("alice"), (96, 96));
    assert_eq!([second, first].map(|id| score(&w, id)), after);
    w.done(block);
    // The new occupant of the front slot loses the tie to Bob's lower ID.
    assert_eq!(w.job(other).state, JobState::Running);
    w.done(other);
    assert_eq!(w.job(second).state, JobState::Running);
    let mut cfg = w.core.config().clone();
    cfg.params.enable_user_top = false;
    w.input(Input::Configured(Box::new(cfg)));
    assert_eq!(
        failed(&w.ask_as(1, named(ALICE), top(&[first]))),
        Some(ErrorCode::AccessDenied)
    );
}

#[test]
fn outside_jobs_are_neither_donors_nor_recipients() {
    let mut cfg = config(1);
    cfg.params.enable_user_top = true;
    cfg.partitions
        .push(PartitionConfig::simple("side", vec!["n0".into()]));
    let mut w = World::with(cfg);
    w.submit(batch(32));
    let a = w.submit(batch(32));
    let b = w.submit(batch(32));
    let others = [
        w.submit_as(OTHER, batch(32)),
        w.submit(JobSpec {
            account: Some("other".into()),
            ..batch(32)
        }),
        w.submit(JobSpec {
            partitions: vec!["side".into()],
            ..batch(32)
        }),
        w.submit(JobSpec {
            partitions: vec!["main".into(), "side".into()],
            ..batch(32)
        }),
    ];
    let before = others.map(|id| score(&w, id));
    for id in others {
        assert!(
            failed(&w.ask(ROOT, top(&[b, id]))).is_some(),
            "mismatched {id}"
        );
        assert_eq!(score(&w, a), (1_000_000, 0));
    }
    assert_eq!(w.ask(USER, top(&[b])), OK);
    assert_eq!(score(&w, a), (999_999, 1));
    assert_eq!(others.map(|id| score(&w, id)), before);
}

#[test]
fn narrow_tokens_cannot_spend_a_sibling_or_old_scopes_priority() {
    let mut cfg = config(1);
    cfg.params.enable_user_top = true;
    let mut w = World::with(cfg);
    w.submit(batch(32));
    for path in ["one", "two"] {
        assert_eq!(
            w.ask(
                USER,
                Request::OpenScope {
                    path: path.into(),
                    limits: Box::default()
                }
            ),
            OK
        );
    }
    let scoped = |path: &str| JobSpec {
        scope: Some(path.into()),
        ..batch(32)
    };
    let old = w.submit(scoped("one"));
    w.wait(1);
    let peer = w.submit(scoped("two"));
    let a = w.submit(scoped("one"));
    let b = w.submit(scoped("one"));
    let confined = Caller {
        scoped_token: true,
        scope: Some("one".into()),
        scope_opened: Some(Time(1000)),
        ..cred(USER).into()
    };
    for id in [old, peer] {
        assert_eq!(
            failed(&w.ask_as(1, confined.clone(), top(&[b, id]))),
            Some(ErrorCode::AccessDenied)
        );
    }
    assert_eq!(w.ask_as(1, confined, top(&[b])), OK);
    assert_eq!([old, peer, b].map(|id| score(&w, id)), [(1_000_000, 0); 3]);
    assert_eq!(score(&w, a), (999_999, 1));
}

#[test]
fn an_unrepresentable_tie_refuses_the_whole_permutation() {
    let mut w = World::new();
    w.submit(batch(32));
    let a = w.submit(batch(32));
    let b = w.submit(JobSpec {
        nice: 999_999,
        ..batch(32)
    });
    let c = w.submit(JobSpec {
        nice: 999_999,
        ..batch(32)
    });
    let before = w.log.len();
    assert_eq!(failed(&w.ask(ROOT, top(&[c, b]))), Some(ErrorCode::Invalid));
    assert_eq!(w.log.len(), before);
    assert_eq!(
        [a, b, c].map(|id| score(&w, id)),
        [(1_000_000, 0), (1, 999_999), (1, 999_999)]
    );
    assert_eq!(crate::machine::top::adjust(0, 2, i128::MAX, 1), None);
}

#[test]
fn an_exact_array_task_does_not_move_its_siblings_as_a_block() {
    let mut w = World::new();
    w.submit(batch(32));
    let base = w.submit(array(3, None));
    let later = JobId(base.0 + 2);
    let task = w.job(later).array.unwrap().task;
    let pick = JobSel {
        job: base,
        tasks: Some(vec![TaskRange {
            first: task,
            last: task,
            step: 1,
        }]),
    };
    assert_eq!(w.ask(ROOT, Request::Top(vec![pick])), OK);
    assert_eq!(score(&w, later), (1_000_000, 0));
    assert_eq!(score(&w, base), (999_999, 1));
}
