//! Failures, stale members, restart and authorization.

use super::*;
use crate::service::{Command as C, Membership, Plan, Saved};

fn deploy(replicas: u32, spares: u32, capacity: u32, elastic: bool) -> JobSpec {
    let plan = Plan {
        replicas,
        spares,
        capacity,
        elastic,
    };
    let mut spec = batch(1);
    spec.requeue = Some(true);
    spec.res.max_nodes = Some(1);
    spec.res.exclusive = elastic;
    spec.service = Some(plan);
    spec.array = Some(plan.slots());
    spec
}

fn call(w: &mut World, id: JobId, command: C) -> Membership {
    let Reply::Service(view) = w.ask(USER, Request::Service(id, command)) else {
        panic!("service request failed")
    };
    view.members
}

fn denied(w: &mut World, id: JobId, command: C) {
    assert!(matches!(
        w.ask(USER, Request::Service(id, command)),
        Reply::Refused(_)
    ));
}

#[test]
fn an_elastic_spare_replaces_only_the_failed_rank_and_fences_the_old_view() {
    let mut w = World::with(config(3));
    let base = w.submit(deploy(2, 1, 3, true));
    let runs = [0, 1, 2].map(|i| w.job(JobId(base.0 + i)).run());
    let [leader, peer, spare] = runs;
    for run in runs {
        call(&mut w, base, C::Ready(run));
    }
    let g = call(&mut w, base, C::Status).generation;
    call(&mut w, base, C::Join(leader, g));
    denied(&mut w, base, C::Check(leader, g));
    call(&mut w, base, C::Join(peer, g));
    call(&mut w, base, C::Check(leader, g));
    denied(&mut w, base, C::Join(spare, g));
    let save = Saved {
        sequence: 2,
        id: "disk/step-300".into(),
    };
    denied(&mut w, base, C::Save(peer, g, save.clone()));
    call(&mut w, base, C::Save(leader, g, save.clone()));
    denied(
        &mut w,
        base,
        C::Save(
            leader,
            g,
            Saved {
                sequence: 2,
                id: "other".into(),
            },
        ),
    );
    let failed = w.job(leader.job).alloc.as_ref().unwrap().nodes[0].node;
    w.report(failed.0, leader.job, NodeEnd::BadNode, 1, 0);
    let second = call(&mut w, base, C::Status);
    assert_eq!(second.active(), &[spare, peer]);
    assert_eq!(second.saved, Some(save.clone()));
    assert_eq!(w.state(leader.job).0, JobState::Pending);
    assert_eq!(w.core.jobs_on(failed).count(), 0);
    assert!(!second.formed());
    w.restart();
    let next = second.generation;
    assert_eq!(call(&mut w, base, C::Status), second);
    denied(&mut w, base, C::Check(peer, g));
    denied(&mut w, base, C::Ready(leader));
    denied(&mut w, base, C::Save(leader, next, save));
    call(&mut w, base, C::Join(spare, next));
    assert!(call(&mut w, base, C::Join(peer, next)).formed());
    call(&mut w, base, C::Check(spare, next));
    assert_eq!(w.job(peer.job).attempt, 0);
}

#[test]
fn growth_is_bounded_and_shrink_does_not_release_a_running_process() {
    let mut w = World::with(config(3));
    let id = w.submit(deploy(1, 1, 3, true));
    let [a, b, c] = [0, 1, 2].map(|i| JobId(id.0 + i));
    assert_eq!(w.state(c).0, JobState::Pending);
    let mut generation = 0;
    for job in [a, b] {
        let run = w.job(job).run();
        generation = call(&mut w, id, C::Ready(run)).generation;
    }
    denied(&mut w, id, C::Scale(generation, 3));
    assert!(matches!(
        w.ask(OTHER, Request::Service(id, C::Status)),
        Reply::Refused(_)
    ));
    let grown = call(&mut w, id, C::Scale(generation, 2));
    assert_eq!(w.state(c).0, JobState::Running);
    denied(&mut w, id, C::Scale(generation, 1));
    let third = w.job(c).run();
    call(&mut w, id, C::Ready(third));
    call(&mut w, id, C::Scale(grown.generation, 1));
    let waiting = w.submit(batch(1));
    assert_eq!(w.state(waiting).0, JobState::Pending);
    denied(&mut w, id, C::Ready(third));
    let node = w.job(c).alloc.as_ref().unwrap().nodes[0].node;
    w.report(node.0, c, NodeEnd::Ended, 0, 0);
    assert_eq!(w.state(waiting).0, JobState::Running);
    assert_eq!(w.state(c).0, JobState::Pending);
    w.restart();
    let stopped = call(&mut w, id, C::Stop);
    assert_eq!(stopped.enabled, []);
    assert_eq!(w.state(c).0, JobState::Cancelled);
    assert!(w.job(a).ending.is_some() && w.job(b).ending.is_some());
    denied(&mut w, id, C::Scale(stopped.generation, 1));
}

#[test]
fn service_retries_with_backoff_then_holds_and_never_restarts_on_stop() {
    let mut cfg = config(1);
    cfg.params.max_requeue = 2;
    let mut w = World::with(cfg);
    let id = w.submit(deploy(1, 0, 1, false));
    for delay in [1, 2] {
        let run = w.job(id).run();
        let gen1 = call(&mut w, id, C::Ready(run)).generation;
        call(&mut w, id, C::Join(run, gen1));
        w.report(0, id, NodeEnd::Ended, 42, 0);
        assert_eq!(w.state(id).0, JobState::Pending);
        denied(&mut w, id, C::Check(run, gen1));
        w.restart();
        w.wait(delay);
        assert_eq!(w.state(id).0, JobState::Running);
    }
    w.done(id);
    assert_eq!(w.job(id).hold, Some(crate::job::Hold::Admin));
    assert_eq!(w.ask(ROOT, Request::Release(sel(id))), OK);
    call(&mut w, id, C::Stop);
    w.done(id);
    assert_eq!(w.state(id).0, JobState::Cancelled);
    w.wait(120);
    assert_eq!(w.state(id).0, JobState::Cancelled);
}

#[test]
fn a_balanced_batch_needs_fresh_rates_and_a_confirmed_barrier() {
    let mut w = World::with(config(2));
    let base = w.submit(deploy(2, 0, 2, true));
    let [a, b] = [base, JobId(base.0 + 1)].map(|id| w.job(id).run());
    call(&mut w, base, C::Ready(a));
    let g = call(&mut w, base, C::Ready(b)).generation;
    call(&mut w, base, C::Join(a, g));
    let before = call(&mut w, base, C::Join(b, g));
    denied(&mut w, base, C::Balance(g, 30, false));
    w.wait(1);
    for (run, steps) in [(a, 10), (b, 20)] {
        assert_eq!(
            w.ask(
                USER,
                Request::Work {
                    run,
                    update: crate::work::Update::Progress(steps)
                }
            ),
            OK
        );
    }
    denied(&mut w, base, C::Balance(g, 1, false));
    denied(&mut w, base, C::Balance(g, 30, true));
    let Reply::Service(view) = w.ask(USER, Request::Service(base, C::Balance(g, 30, false))) else {
        panic!()
    };
    assert_eq!(view.members, before);
    let proposal = view.proposed.unwrap();
    assert_eq!(proposal.ms, 1000);
    assert_eq!(
        proposal
            .shares
            .iter()
            .map(|s| (s.worker, s.items))
            .collect::<Vec<_>>(),
        vec![(b, 20), (a, 10)]
    );
    assert_eq!(call(&mut w, base, C::Status), before);
    call(
        &mut w,
        base,
        C::Save(
            a,
            g,
            Saved {
                sequence: 1,
                id: "shared/one".into(),
            },
        ),
    );
    let installed = call(&mut w, base, C::Balance(g, 30, true));
    assert_eq!(installed.balance.as_ref(), Some(&proposal));
    assert_eq!(installed.active(), &[b, a]);
    assert!(!installed.formed());
    w.restart();
    assert_eq!(call(&mut w, base, C::Status), installed);
    denied(&mut w, base, C::Balance(g, 30, true));
    denied(&mut w, base, C::Check(a, g));
    let next = installed.generation;
    call(&mut w, base, C::Join(b, next));
    denied(&mut w, base, C::Check(b, next));
    call(&mut w, base, C::Join(a, next));
    denied(&mut w, base, C::Balance(next, 30, false));
    w.wait(1);
    for (run, steps) in [(a, 12), (b, 31)] {
        assert_eq!(
            w.ask(
                USER,
                Request::Work {
                    run,
                    update: crate::work::Update::Progress(steps)
                }
            ),
            OK
        );
    }
    call(&mut w, base, C::Balance(next, 30, false));
    denied(&mut w, base, C::Balance(next, 30, true));
    w.wait(60);
    denied(&mut w, base, C::Balance(next, 30, false));
    assert_eq!(call(&mut w, base, C::Scale(next, 1)).balance, None);
}

#[test]
fn standby_and_growth_slots_count_at_admission() {
    let mut cfg = config(1);
    cfg.params.max_jobs = 2;
    let mut w = World::with(cfg);
    for mut spec in [
        deploy(1, 1, 3, true),
        deploy(0, 0, 1, true),
        deploy(1, 1, 1, false),
    ] {
        assert!(matches!(
            w.ask(USER, Request::Submit(Box::new(spec.clone()))),
            Reply::Refused(_)
        ));
        spec.array = None;
        assert!(matches!(
            w.ask(USER, Request::Submit(Box::new(spec))),
            Reply::Refused(_)
        ));
    }
    assert_eq!(w.core.state().next_job, 1);
    assert!(w.core.state().services.is_empty());
}
