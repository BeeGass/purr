//! Admission, replay and settlement of internal scheduling credits.

use super::*;
use crate::credits::{Balance, Market, Order, Price};

fn site(allowance: u64) -> World {
    let mut cfg = config(1);
    cfg.params.market = Some(Market {
        allowance,
        cpu: 2,
        gpu: 20,
        hours: (1, 6),
        percent: 50,
    });
    World::with(cfg)
}

fn balance(w: &World, uid: u32) -> Balance {
    w.core
        .state()
        .credits
        .get(&uid)
        .copied()
        .unwrap_or_default()
}

fn order(spot: bool, max: Option<u64>) -> JobSpec {
    JobSpec {
        pricing: Some(Box::new(Order {
            spot,
            max,
            contract: None,
        })),
        ..batch(1)
    }
}

#[test]
fn test_only_uses_the_same_terms_without_consuming_money_or_job_ids() {
    let mut w = site(1200);
    let before = w.core.state().next_job;
    for (spot, rate, required) in [(false, 2, 1200), (true, 1, 600)] {
        let r = w.ask(
            USER,
            Request::TestSubmit(Box::new(order(spot, Some(required)))),
        );
        let Reply::Estimate {
            credits: Some(q),
            start,
            ..
        } = r
        else {
            panic!("unexpected {r:?}")
        };
        assert_eq!(
            (q.price.rate, q.required, q.available),
            (rate, required, Some(1200))
        );
        assert_eq!(q.price.eligible, start);
    }
    assert_eq!(w.core.state().next_job, before);
    assert_eq!(balance(&w, USER), Balance::default());
    assert_eq!(w.refuse(order(true, Some(599))), ErrorCode::Credits);
    let cheap = w.submit(order(true, Some(600)));
    assert_eq!(w.state(cheap), (JobState::Pending, Reason::BeginTime));
    let change = |field| Request::Update {
        jobs: JobSel::job(cheap),
        changes: vec![field],
    };
    for op in [
        JobChange::Begin(Time(0)),
        JobChange::Limit(Span::from_secs(601)),
    ] {
        assert_eq!(failed(&w.ask(ROOT, change(op))), Some(ErrorCode::Credits));
    }
    w.wait(3600);
    assert_eq!(w.state(cheap).0, JobState::Running);
    w.wait(2);
    w.done(cheap);
    assert_eq!(
        balance(&w, USER),
        Balance {
            spent: 2,
            reserved: 0
        }
    );
}

#[test]
fn concurrent_quotes_cannot_double_spend_and_cancellation_releases_the_hold() {
    let mut w = site(1200);
    let mut work = batch(1);
    work.hold = true;
    work.key = Some("one".into());
    let before = Request::TestSubmit(Box::new(work.clone()));
    for conn in [1, 2] {
        assert!(matches!(
            w.ask_on(conn, USER, before.clone()),
            Reply::Estimate { .. }
        ));
    }
    let first = w.submit(work.clone());
    assert_eq!(w.submit(work), first, "repeated key does not reserve twice");
    assert_eq!(w.refuse(batch(1)), ErrorCode::Credits);
    assert_eq!(balance(&w, USER).reserved, 1200);
    w.submit_as(OTHER, batch(1));
    w.restart();
    w.ask(USER, cancel(first));
    assert_eq!(balance(&w, USER), Balance::default());
    assert_eq!(balance(&w, OTHER).reserved, 1200);
    w.submit(batch(1));
    let back = w.ask(USER, Request::Undo(sel(first)));
    assert!(
        matches!(back, Reply::Undone { ref failed, .. } if failed[0].1.code == ErrorCode::Credits)
    );
}

#[test]
fn partial_use_and_replay_charge_only_active_seconds_once() {
    let mut w = site(1200);
    let job = w.submit(batch(1));
    w.wait(3);
    w.ask(
        ROOT,
        Request::Suspend {
            jobs: sel(job),
            on: true,
        },
    );
    w.wait(12);
    w.ask(
        ROOT,
        Request::Suspend {
            jobs: sel(job),
            on: false,
        },
    );
    w.wait(2);
    w.ask(USER, cancel(job));
    assert_eq!(
        balance(&w, USER).reserved,
        1200,
        "nodes still own the allocation"
    );
    w.report(0, job, NodeEnd::Ended, 0, 15);
    let settled = Balance {
        spent: 10,
        reserved: 0,
    };
    assert_eq!(balance(&w, USER), settled);
    w.restart();
    w.wait(1000);
    assert_eq!(
        balance(&w, USER),
        settled,
        "purging a record must not refill the account"
    );
    assert_eq!(w.refuse(batch(1)), ErrorCode::Credits);
}

#[test]
fn requeue_charges_the_old_attempt_and_requires_a_new_reservation() {
    let mut w = site(1210);
    let job = w.submit(batch(1));
    let again = || Request::Requeue {
        jobs: sel(job),
        hold: false,
        incomplete: false,
    };
    w.wait(5);
    w.ask(USER, again());
    w.report(0, job, NodeEnd::Ended, 0, 15);
    assert_eq!(w.job(job).attempt, 1);
    assert_eq!(
        balance(&w, USER),
        Balance {
            spent: 10,
            reserved: 1200
        }
    );
    w.wait(1);
    assert_eq!(failed(&w.ask(USER, again())), Some(ErrorCode::Credits));
    w.done(job);
    assert_eq!(
        balance(&w, USER),
        Balance {
            spent: 12,
            reserved: 0
        }
    );
    assert_eq!(failed(&w.ask(USER, again())), Some(ErrorCode::Credits));
}

#[test]
fn arrays_reserve_all_tasks_at_once_and_ignore_client_supplied_prices() {
    let mut w = site(4800);
    let mut spec = array(2, None);
    spec.hold = true;
    spec.pricing = Some(Box::new(Order {
        spot: false,
        max: Some(4799),
        contract: Some(Price {
            rate: 0,
            reserve: 0,
            eligible: Time(0),
            percent: 0,
        }),
    }));
    assert_eq!(w.refuse(spec.clone()), ErrorCode::Credits);
    assert_eq!(balance(&w, USER), Balance::default());
    spec.pricing.as_mut().unwrap().max = None;
    let id = w.submit(spec);
    assert_eq!(balance(&w, USER).reserved, 4800);
    assert_eq!(w.job(id).spec.price().unwrap().rate, 4);
    w.ask(USER, cancel(id));
    assert_eq!(balance(&w, USER), Balance::default());
    let mut free = World::new();
    assert_eq!(free.refuse(order(true, None)), ErrorCode::Unsupported);
    free.submit(batch(1));
    assert_eq!(free.core.state().credits.len(), 0);
}

#[test]
fn reconfiguration_keeps_accepted_terms_and_rechecks_a_stale_ceiling() {
    let mut w = site(2400);
    let work = order(false, Some(1200));
    let first = w.submit(work.clone());
    let mut cfg = w.core.config().clone();
    cfg.params.market.as_mut().unwrap().cpu = 4;
    w.input(Input::Configured(Box::new(cfg)));
    w.restart();
    assert_eq!(w.refuse(work), ErrorCode::Credits);
    w.wait(2);
    w.done(first);
    assert_eq!(
        balance(&w, USER),
        Balance {
            spent: 4,
            reserved: 0
        }
    );
    let second = w.submit_as(OTHER, batch(1));
    assert_eq!(w.job(second).spec.price().unwrap().rate, 4);
}

#[test]
fn rounding_gpu_shares_overnight_prices_and_overflow_are_explicit() {
    let mut market = site(10).core.config().params.market.unwrap();
    market.hours = (22, 6);
    let at = |h: i64| Time::from_secs(h * 3600);
    assert_eq!(market.eligibility(at(23), false), (at(23), 50));
    assert_eq!(market.eligibility(at(5), true), (at(5), 50));
    assert_eq!(market.eligibility(at(6), true), (at(22), 50));
    assert_eq!(market.eligibility(at(6), false), (at(6), 100));
    let price = market.price(at(22), 50, 2, 250_000, Span(1001)).unwrap();
    assert_eq!((price.rate, price.reserve), (5, 10));
    assert_eq!(
        (
            price.debit(Span(0)),
            price.debit(Span(1)),
            price.debit(Span(5000))
        ),
        (0, 5, 10)
    );
    assert!(market.price(at(6), 100, u64::MAX, 0, Span(1000)).is_none());
    assert!(market.price(at(6), 100, 1, 0, Span::UNLIMITED).is_none());
}
