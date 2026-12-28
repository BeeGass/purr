//! Pool accounting across partitions, licence alternatives, retries and recovery.

use super::*;
use crate::budget::{Demand, Domain};

fn site() -> World {
    let mut cfg = config(1);
    let mut other = PartitionConfig::simple("other", vec!["n0".into()]);
    other.default = false;
    cfg.partitions.push(other);
    cfg.params.licenses = vec![("a".into(), 1), ("b".into(), 1)];
    cfg.params.budgets = vec![
        Domain {
            name: "rack".into(),
            partitions: vec!["main".into()],
            limit: Demand {
                watts: 800,
                ..Demand::default()
            },
            floor: Demand {
                watts: 100,
                ..Demand::default()
            },
        },
        Domain {
            name: "row".into(),
            partitions: vec!["main".into(), "other".into()],
            limit: Demand {
                watts: 1000,
                io_mibps: 100,
                network_mbps: 200,
                metadata_ops: 300,
                nvme_mib: 1000,
            },
            floor: Demand::default(),
        },
    ];
    World::with(cfg)
}

fn ask(part: &str, watts: u32, io_mibps: u32, network_mbps: u32) -> JobSpec {
    let mut job = batch(1);
    job.partitions = vec![part.into()];
    job.res.set_extras(|e| {
        e.budget = Demand {
            watts,
            io_mibps,
            network_mbps,
            ..Demand::default()
        }
    });
    job
}

#[test]
fn scratch_and_metadata_are_independent_claims_held_through_cleanup() {
    for (metadata, nvme) in [(201, 0), (0, 501)] {
        let mut w = site();
        let storage = |ops, space| {
            let mut spec = batch(1);
            spec.res.set_extras(|e| {
                e.budget.metadata_ops = ops;
                e.budget.nvme_mib = space;
            });
            spec
        };
        let first = w.submit(storage(100, 500));
        let next = w.submit(storage(metadata, nvme));
        assert_eq!(w.state(next).0, JobState::Pending);
        w.restart();
        assert_eq!(w.ask(USER, cancel(first)), OK);
        assert_eq!(w.state(next).0, JobState::Pending);
        w.done(first);
        assert_eq!(w.state(next).0, JobState::Running);
    }
}

#[test]
fn a_new_domain_name_and_higher_floor_reprice_live_allocations() {
    let mut w = site();
    let mut spec = ask("main", 500, 0, 0);
    spec.res.set_extras(|e| e.licenses = Some("a".into()));
    let first = w.submit(spec);
    let mut cfg = w.core.config().clone();
    cfg.params.budgets[1].name = "room".into();
    cfg.params.budgets[1].limit.watts = 600;
    cfg.params.budgets[1].floor.watts = 550;
    w.input(Input::Configured(Box::new(cfg)));
    let held = &w.job(first).alloc.as_ref().unwrap().licenses;
    assert!(held.contains(&("a".into(), 1)));
    assert!(held.contains(&("purr.budget.room.watts".into(), 550)));
    assert!(!held.iter().any(|(n, _)| n.contains(".row.")));
    let next = w.submit(ask("other", 100, 0, 0));
    w.restart();
    assert_eq!(w.state(next).0, JobState::Pending);
    w.done(first);
    assert_eq!(w.state(next).0, JobState::Running);
}

#[test]
fn an_extreme_new_floor_blocks_only_that_domain_until_holders_return() {
    let mut w = World::new();
    let jobs = (0..5).map(|_| w.submit(batch(1))).collect::<Vec<_>>();
    let mut cfg = w.core.config().clone();
    let cap = Demand {
        watts: 1_000_000_000,
        ..Demand::default()
    };
    cfg.params.budgets.push(Domain {
        name: "large".into(),
        partitions: vec!["main".into()],
        limit: cap,
        floor: cap,
    });
    w.input(Input::Configured(Box::new(cfg)));
    let next = w.submit(batch(1));
    w.restart();
    for job in jobs {
        assert_eq!(w.state(next).0, JobState::Pending);
        w.done(job);
    }
    assert_eq!(w.state(next).0, JobState::Running);
}

#[test]
fn overlapping_domains_require_every_dimension_and_survive_recovery() {
    for rates in [(501, 0, 0), (400, 21, 0), (400, 0, 51)] {
        let mut w = site();
        let first = w.submit(ask("main", 500, 80, 150));
        let second = w.submit(ask("other", rates.0, rates.1, rates.2));
        assert_eq!(w.state(second), (JobState::Pending, Reason::Licenses));
        w.restart();
        assert_eq!(w.state(second).0, JobState::Pending);
        w.ask(USER, cancel(first));
        assert_eq!(w.state(second).0, JobState::Pending);
        w.report(0, first, NodeEnd::Ended, 0, 15);
        assert_eq!(w.state(second).0, JobState::Running);
    }
}

#[test]
fn ordinary_licence_edits_and_alternatives_cannot_remove_the_floor() {
    let mut w = site();
    let first = w.submit(ask("main", 700, 0, 0));
    let mut bare = batch(1);
    bare.res.set_extras(|e| e.licenses = Some("a|b".into()));
    let user = w.submit(bare.clone());
    assert_eq!(w.state(user).0, JobState::Running);
    let waits = w.submit(bare);
    assert_eq!(w.state(waits).0, JobState::Pending);
    let change = |new| Request::Update {
        jobs: JobSel::job(user),
        changes: vec![JobChange::Licenses(new)],
    };
    assert_eq!(
        failed(&w.ask(ROOT, change(Some("purr.budget.rack.watts:1".into())))),
        Some(ErrorCode::License)
    );
    assert_eq!(w.ask(ROOT, change(None)), OK);
    assert_eq!(w.state(waits).0, JobState::Pending);
    w.restart();
    assert_eq!(w.state(waits).0, JobState::Pending);
    w.done(first);
    assert_eq!(w.state(waits).0, JobState::Running);
}

#[test]
fn uncovered_and_impossible_claims_are_rejected_even_with_allow_zero_lic() {
    let mut w = World::new();
    assert_eq!(w.refuse(ask("main", 1, 0, 0)), ErrorCode::License);
    let mut cfg = site().core.config().clone();
    cfg.params.allow_zero_lic = true;
    let mut w = World::with(cfg);
    assert_eq!(w.refuse(ask("main", 801, 0, 0)), ErrorCode::License);
    assert_eq!(w.refuse(ask("other", 1, u32::MAX, 0)), ErrorCode::License);
}

#[test]
fn a_later_job_cannot_spend_bandwidth_reserved_for_an_earlier_start() {
    let mut w = site();
    let first = w.submit(ask("main", 0, 80, 0));
    let next = w.submit(ask("other", 0, 100, 0));
    let mut later = ask("main", 0, 20, 0);
    later.limit = Some(Span::from_secs(650));
    let too_long = w.submit(later.clone());
    assert_eq!(w.state(too_long).0, JobState::Pending);
    later
        .res
        .set_extras(|e| e.time_min = Some(Span::from_secs(60)));
    let shorter = w.submit(later);
    assert_eq!(w.state(shorter).0, JobState::Running);
    assert_eq!(w.job(shorter).limit, Span::from_secs(600));
    w.done(shorter);
    w.done(first);
    assert_eq!(w.state(next).0, JobState::Running);
    assert_eq!(w.state(too_long).0, JobState::Pending);
}
