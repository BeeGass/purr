//! Aging is independent of launch permission and billing.

use super::*;
use crate::acct::Whose;
use crate::scope::Limits;

fn caps(values: &[(Count, u64)]) -> Settings {
    Settings {
        counts: values.iter().map(|(kind, n)| (*kind, Some(*n))).collect(),
        ..Settings::default()
    }
}

fn world() -> World {
    let mut cfg = config(1);
    cfg.params.weights.age = 1000;
    cfg.params.weights.max_age = Span::from_secs(1000);
    cfg.params.accounting.calc_period = Span::from_secs(1);
    World::accounted_by(cfg)
}

fn age(w: &World, id: JobId) -> i64 {
    w.job(id).accrued(Time(w.now)).secs()
}

fn slots(w: &World, id: Whose) -> u64 {
    w.core
        .accounts_view()
        .accruing
        .iter()
        .find(|c| c.0 == id)
        .map_or(0, |c| c.1)
}

fn hold(w: &mut World, id: JobId) {
    assert_eq!(
        w.ask(
            USER,
            Request::Hold {
                jobs: sel(id),
                as_user: true
            }
        ),
        OK
    );
}

#[test]
fn a_large_waiting_array_charges_every_member_without_earning_age() {
    let mut w = world();
    w.modify(
        Entity::Account,
        "sci",
        caps(&[(Count::GrpSubmit, 257), (Count::GrpJobsAccrue, 2)]),
    );
    let group = Whose::Assoc(w.core.state().accounts.account_assoc("sci").unwrap());
    let parent = w.submit_of(BOB, batch(32));
    let mut spec = array(256, Some(3));
    spec.dependency = after(vec![DepTerm::AfterOk(parent.into())]).dependency;
    w.core.handle(
        Time(w.now),
        Input::Request {
            conn: ConnId(1),
            caller: named(ALICE),
            request: Request::Submit(Box::new(spec)),
        },
    );
    let out = w.core.take();
    assert_eq!(out.fatal, None);
    let [
        Effect::Reply(
            _,
            Reply::Submitted {
                job: first,
                tasks: 256,
                ..
            },
        ),
    ] = out.effects.as_slice()
    else {
        panic!("array admission: {:?}", out.effects);
    };
    w.log.extend(out.events);
    // The first commit can be taken before settle. Blocked members must not
    // occupy any age slots, even temporarily in that committed state.
    assert_eq!(slots(&w, group), 0);
    assert_eq!(w.state(*first), (JobState::Pending, Reason::Dependency));
    assert!(w.core.accounts_view().submitted.contains(&(group, 257)));
    let extra = Request::Submit(Box::new(batch(1)));
    assert_eq!(
        failed(&w.ask_as(1, named(ALICE), extra)),
        Some(ErrorCode::AccountingPolicy)
    );
    assert_eq!(w.ask(USER, cancel(JobId(first.0 + 1))), OK);
    assert!(w.core.accounts_view().submitted.contains(&(group, 256)));
    w.restart();
    assert!(w.core.accounts_view().submitted.contains(&(group, 256)));
    assert_eq!(slots(&w, group), 0);
    w.submit_of(ALICE, batch(1));
}

#[test]
fn inherited_user_and_group_limits_pause_without_consuming_another_groups_slot() {
    let mut w = world();
    w.modify(
        Entity::Account,
        "sci",
        caps(&[(Count::MaxJobsAccrue, 1), (Count::GrpJobsAccrue, 2)]),
    );
    let blocker = w.submit_of(BOB, batch(32));
    let a = w.submit_of(ALICE, batch(32));
    let b = w.submit_of(ALICE, batch(32));
    let c = w.submit_of(BOB, batch(32));
    let account = w.core.state().accounts.account_assoc("sci").unwrap();
    let assoc = w.job(a).spec.assoc;
    assert_eq!(slots(&w, Whose::Assoc(account)), 2);
    assert_eq!(slots(&w, Whose::Assoc(assoc)), 1);
    w.wait(4);
    assert_eq!([age(&w, a), age(&w, b), age(&w, c)], [4, 0, 4]);
    assert_eq!(w.job(a).priority, w.job(b).priority + 4);
    let priorities = w.core.priorities(|_| true);
    let factor = |id| {
        priorities
            .jobs
            .iter()
            .find(|r| r.job == id)
            .unwrap()
            .factors
            .age
    };
    assert_eq!((factor(a), factor(b)), (4, 0));
    hold(&mut w, a);
    assert_eq!(w.job(b).accrue_time(), Some(Time(w.now)));
    w.wait(3);
    w.restart();
    assert_eq!(w.ask(USER, Request::Release(sel(a))), OK);
    w.wait(2);
    assert_eq!([age(&w, a), age(&w, b), age(&w, c)], [4, 5, 9]);
    assert_eq!(w.job(a).accrue_time(), None);
    assert_eq!(w.ask(USER, cancel(b)), OK);
    w.wait(2);
    assert_eq!(age(&w, a), 6);
    w.done(blocker);
    assert_eq!(w.state(c).0, JobState::Running);
    assert_eq!(slots(&w, Whose::Assoc(account)), 1);
}

#[test]
fn qos_group_per_user_and_per_account_count_only_the_job_qos() {
    let mut w = world();
    w.administer(Op::AddQos {
        names: vec!["partition".into()],
        settings: caps(&[(Count::GrpJobsAccrue, 0)]),
    });
    let mut config = w.core.config().clone();
    config.partitions[0].qos = Some("partition".into());
    w.input(Input::Configured(Box::new(config)));
    w.modify(
        Entity::Qos,
        "normal",
        caps(&[
            (Count::MaxJobsAccruePu, 1),
            (Count::MaxJobsAccruePa, 2),
            (Count::GrpJobsAccrue, 3),
        ]),
    );
    w.submit_of(ALICE, batch(32));
    let a = w.submit_of(ALICE, batch(4));
    let b = w.submit_of(ALICE, batch(4));
    let c = w.submit_of(BOB, batch(4));
    let db = &w.core.state().accounts;
    let qos = db.qos_id("normal").unwrap();
    let part = db.qos_id("partition").unwrap();
    let account = db.account_assoc("sci").unwrap();
    w.wait(2);
    assert_eq!([age(&w, a), age(&w, b), age(&w, c)], [2, 0, 2]);
    assert_eq!(slots(&w, Whose::Qos(qos)), 2);
    assert_eq!(slots(&w, Whose::Qos(part)), 0);
    assert_eq!(slots(&w, Whose::QosUser(qos, USER)), 1);
    assert_eq!(slots(&w, Whose::QosAccount(qos, account)), 2);
    w.modify(Entity::Qos, "normal", caps(&[(Count::MaxJobsAccruePa, 1)]));
    w.wait(3);
    assert_eq!([age(&w, a), age(&w, b), age(&w, c)], [5, 0, 2]);
    w.modify(Entity::Qos, "normal", caps(&[(Count::GrpJobsAccrue, 0)]));
    w.wait(2);
    assert_eq!(slots(&w, Whose::Qos(qos)), 0);
    assert_eq!(age(&w, a), 5);
}

#[test]
fn a_zero_cap_cannot_prevent_a_launch_or_requeue_and_unauthorized_time_is_not_recovered() {
    let mut w = world();
    w.modify(Entity::User, "alice", caps(&[(Count::MaxJobsAccrue, 0)]));
    let occupied = w.submit_of(BOB, batch(32));
    let waiting = w.submit_of(
        ALICE,
        JobSpec {
            requeue: Some(true),
            ..batch(32)
        },
    );
    w.wait(3);
    assert_eq!(age(&w, waiting), 0);
    w.done(occupied);
    assert_eq!(w.state(waiting).0, JobState::Running);
    assert_eq!(
        w.ask(
            USER,
            Request::Requeue {
                jobs: sel(waiting),
                hold: true,
                incomplete: false
            }
        ),
        OK
    );
    w.done(waiting);
    assert_eq!(w.job(waiting).attempt, 1);
    w.submit_of(BOB, batch(32));
    w.wait(1);
    assert_eq!(w.ask(USER, Request::Release(sel(waiting))), OK);
    w.wait(2);
    assert_eq!(age(&w, waiting), 0);
    w.modify(
        Entity::User,
        "alice",
        Settings {
            counts: vec![(Count::MaxJobsAccrue, None)],
            ..Settings::default()
        },
    );
    w.wait(2);
    assert_eq!(age(&w, waiting), 2);
    let other = w.submit_of(ALICE, batch(1));
    assert_eq!(w.job(other).accrual, None);
}

#[test]
fn dependencies_begin_times_and_holds_do_not_take_slots_but_always_overrides_all_three() {
    let mut w = world();
    w.modify(Entity::Account, "sci", caps(&[(Count::GrpJobsAccrue, 1)]));
    let first = w.submit_of(ALICE, batch(32));
    let held = w.submit_of(
        ALICE,
        JobSpec {
            hold: true,
            ..batch(1)
        },
    );
    let delayed = w.submit_of(
        ALICE,
        JobSpec {
            begin: Some(Time(w.now) + Span::from_secs(20)),
            ..batch(1)
        },
    );
    let dependent = w.submit_of(ALICE, after(vec![DepTerm::AfterOk(first.into())]));
    let eligible = w.submit_of(ALICE, batch(1));
    w.wait(3);
    for id in [held, delayed, dependent] {
        assert_eq!(age(&w, id), 0);
    }
    assert_eq!(age(&w, eligible), 3);
    let mut config = w.core.config().clone();
    config.params.accounting.flags.accrue_always = true;
    w.input(Input::Configured(Box::new(config)));
    w.wait(2);
    for id in [held, delayed, dependent, eligible] {
        assert_eq!(age(&w, id), 5);
    }
    let sci = w.core.state().accounts.account_assoc("sci").unwrap();
    assert_eq!(slots(&w, Whose::Assoc(sci)), 4);
    w.restart();
    w.wait(2);
    assert_eq!(age(&w, dependent), 7);
}

#[test]
fn stopped_scopes_give_back_slots_and_resumption_never_borrows_stopped_time() {
    let mut w = world();
    w.modify(Entity::User, "alice", caps(&[(Count::MaxJobsAccrue, 1)]));
    let limits = Limits {
        failures: Some(1),
        ..Limits::default()
    };
    assert_eq!(
        w.ask(
            USER,
            Request::OpenScope {
                path: "trial".into(),
                limits: Box::new(limits)
            }
        ),
        OK
    );
    let inside = || JobSpec {
        scope: Some("trial".into()),
        ..batch(32)
    };
    let first = w.submit_of(ALICE, inside());
    let second = w.submit_of(ALICE, inside());
    let third = w.submit_of(ALICE, batch(32));
    let fourth = w.submit_of(ALICE, batch(32));
    w.wait(2);
    w.report(0, first, NodeEnd::Ended, 1, 0);
    assert_eq!(w.state(second).1, Reason::ScopeStopped);
    assert_eq!(w.state(third).0, JobState::Running);
    w.wait(2);
    assert_eq!((age(&w, second), age(&w, fourth)), (2, 2));
    assert_eq!(w.ask(USER, Request::ResumeScope("trial".into())), OK);
    w.wait(3);
    assert_eq!((age(&w, second), age(&w, fourth)), (2, 5));
}

#[test]
fn a_requeued_attempt_cannot_win_with_the_previous_attempts_age() {
    let mut w = world();
    w.modify(Entity::Account, "sci", caps(&[(Count::GrpJobsAccrue, 1)]));
    let first = w.submit_of(BOB, batch(32));
    let old = w.submit_of(
        ALICE,
        JobSpec {
            requeue: Some(true),
            ..batch(32)
        },
    );
    w.wait(8);
    w.done(first);
    let waiting = w.submit_of(BOB, batch(32));
    w.wait(2);
    assert!(w.job(old).priority > w.job(waiting).priority);
    assert_eq!(
        w.ask(
            USER,
            Request::Requeue {
                jobs: sel(old),
                hold: false,
                incomplete: false
            }
        ),
        OK
    );
    w.done(old);
    assert_eq!(w.state(waiting).0, JobState::Running);
    assert_eq!((w.job(old).attempt, age(&w, old)), (1, 0));
}

#[test]
fn without_age_limits_no_clock_or_extra_journal_entry_is_needed() {
    let mut w = world();
    w.submit_of(BOB, batch(32));
    let id = w.submit_of(ALICE, batch(1));
    w.wait(3);
    assert_eq!(w.job(id).accrual, None);
    assert_eq!(age(&w, id), 3);
    assert!(!w.log.iter().any(|e| matches!(e, Event::Accrual(_))));
}

#[test]
fn cancellation_and_undo_skip_time_outside_the_queue() {
    let mut w = world();
    w.modify(Entity::Account, "sci", caps(&[(Count::GrpJobsAccrue, 1)]));
    w.submit_of(BOB, batch(32));
    let a = w.submit_of(ALICE, batch(1));
    w.wait(3);
    w.ask(USER, cancel(a));
    w.wait(4);
    w.ask(USER, Request::Undo(sel(a)));
    w.wait(2);
    assert_eq!(age(&w, a), 5);
}
