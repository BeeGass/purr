//! Policy must not free a single resource until its holder reports completion.

use super::*;
use crate::cluster::{Disposition, PreemptType};
use crate::work::Update;

fn site(action: Disposition, exempt: i64) -> World {
    let mut cfg = config(1);
    cfg.params.preempt_type = PreemptType::Partition;
    cfg.params.preempt_exempt = Span::from_secs(exempt);
    cfg.params.requeue = true;
    cfg.partitions[0].preempt = action;
    cfg.partitions[0].preempt_grace = Span::from_secs(35);
    let mut high = PartitionConfig::simple("urgent", vec!["n0".into()]);
    high.default = false;
    high.priority_tier = 2;
    cfg.partitions.push(high);
    World::with(cfg)
}

fn request(part: &str, cpus: u32) -> JobSpec {
    JobSpec {
        partitions: vec![part.into()],
        ..batch(cpus)
    }
}

#[test]
fn priority_needs_both_permission_and_a_feasible_start() {
    for (action, part) in [(Disposition::Off, "urgent"), (Disposition::Requeue, "main")] {
        let mut w = site(action, 0);
        let id = w.submit(request("main", 32));
        let next = w.submit_as(
            ROOT,
            JobSpec {
                nice: -100,
                ..request(part, 32)
            },
        );
        assert_eq!(w.state(next).0, JobState::Pending);
        assert_eq!(w.state(id).0, JobState::Running);
    }
    let mut w = site(Disposition::Requeue, 0);
    let protected = w.submit(request("urgent", 16));
    let low = w.submit(request("main", 16));
    let big = w.submit(request("urgent", 32));
    assert_eq!(w.state(low).0, JobState::Running);
    w.done(protected);
    assert_eq!(w.state(low).0, JobState::Preempted);
    assert_eq!(w.state(big).0, JobState::Pending);
}

#[test]
fn a_deadline_inside_the_victims_grace_does_not_cause_preemption() {
    for extra in [0, 1, 34_999, 35_000] {
        let mut w = site(Disposition::Requeue, 0);
        let old = w.submit(request("main", 32));
        let incoming = w.submit(JobSpec {
            deadline: Some(Time(600_000 + extra)),
            ..request("urgent", 32)
        });
        assert_eq!(w.state(incoming).0, JobState::Pending);
        assert_eq!(w.job(old).is_completing(), extra >= 35_000);
    }
}

#[test]
fn the_exemption_expires_without_polling_and_preemption_survives_recovery() {
    let mut w = site(Disposition::Requeue, 15);
    let id = w.submit(request("main", 32));
    let next = w.submit(request("urgent", 32));
    assert_eq!(w.job(id).alloc.as_ref().unwrap().grace, Span::from_secs(35));
    w.wait(14);
    assert_eq!(w.state(id).0, JobState::Running);
    w.restart();
    w.wait(1);
    let displaced = w.job(id).work.as_ref().unwrap().displaced.unwrap();
    assert_eq!(displaced.for_run, w.job(next).run());
    w.restart();
    assert_eq!(w.state(next).0, JobState::Pending);
    assert!(w.job(id).holds_resources());
    w.report(0, id, NodeEnd::Yielded, 0, 15);
    assert_eq!(w.state(next).0, JobState::Running);
    assert_eq!(w.state(id).0, JobState::Pending);
    w.done(next);
    assert_eq!(w.job(id).attempt, 1);
    assert_eq!(w.state(id).0, JobState::Running);
}

#[test]
fn cancel_mode_is_not_undone_by_removing_the_policy_or_by_a_lost_node() {
    for end in [NodeEnd::Yielded, NodeEnd::Lost] {
        let mut w = site(Disposition::Cancel, 0);
        let id = w.submit(request("main", 32));
        w.submit(request("urgent", 32));
        assert_eq!(w.state(id).0, JobState::Preempted);
        let mut cfg = w.core.config().clone();
        cfg.params.preempt_type = PreemptType::None;
        w.input(Input::Configured(Box::new(cfg)));
        w.restart();
        w.report(0, id, end, 0, 15);
        assert_eq!(w.state(id).0, JobState::Preempted);
        assert!(w.job(id).end.is_some());
        assert_eq!(w.job(id).attempt, 0);
    }
}

#[test]
fn one_victim_is_preferred_to_two_and_progress_breaks_a_tie() {
    let mut w = site(Disposition::Requeue, 0);
    let high = w.submit(request("main", 8));
    let low = w.submit(request("main", 8));
    let large = w.submit(request("main", 16));
    let next = w.submit(request("urgent", 16));
    assert_eq!(w.state(large).0, JobState::Preempted);
    assert_eq!(w.state(low).0, JobState::Running);
    w.report(0, large, NodeEnd::Yielded, 0, 15);
    assert_eq!(w.state(next).0, JobState::Running);
    for (job, steps) in [(high, 70), (low, 8)] {
        let run = w.job(job).run();
        assert_eq!(
            w.ask(
                USER,
                Request::Work {
                    run,
                    update: Update::Progress(steps)
                }
            ),
            OK
        );
    }
    w.submit(request("urgent", 8));
    assert_eq!(w.state(high).0, JobState::Running);
    assert_eq!(w.state(low).0, JobState::Preempted);
}

#[test]
fn saving_soon_is_protected_ahead_of_a_job_with_more_lifetime_steps() {
    let mut w = site(Disposition::Requeue, 0);
    let soon = w.submit(request("main", 16));
    let just_saved = w.submit(request("main", 16));
    for (job, steps, every) in [(soon, 99, 100), (just_saved, 800, 200)] {
        let run = w.job(job).run();
        let update = Update::Interval(steps, std::num::NonZeroU64::new(every).unwrap());
        assert_eq!(w.ask(USER, Request::Work { run, update }), OK);
    }
    w.restart();
    let run = w.job(soon).run();
    let update = Update::Interval(100, std::num::NonZeroU64::new(500).unwrap());
    assert_eq!(
        failed(&w.ask(USER, Request::Work { run, update })),
        Some(ErrorCode::Invalid)
    );
    w.submit(request("urgent", 16));
    assert_eq!(w.state(soon).0, JobState::Running);
    assert_eq!(w.state(just_saved).0, JobState::Preempted);
}

#[test]
fn policy_preemption_obeys_checkpoint_confirmation_and_cancellation() {
    for (confirm, cancel_it) in [(false, false), (true, false), (true, true)] {
        let mut w = site(Disposition::Requeue, 0);
        let id = w.submit(JobSpec {
            save_and_yield: true,
            ..request("main", 32)
        });
        let run = w.job(id).run();
        let next = w.submit(request("urgent", 32));
        if confirm {
            assert_eq!(
                w.ask(
                    USER,
                    Request::Work {
                        run,
                        update: Update::Checkpoint("saved".into()),
                    }
                ),
                OK
            );
        }
        if cancel_it {
            assert_eq!(w.ask(USER, cancel(id)), OK);
        }
        w.report(0, id, NodeEnd::Yielded, 0, 15);
        w.done(next);
        if cancel_it {
            assert_eq!(w.state(id).0, JobState::Cancelled);
        } else if confirm {
            assert_eq!(w.state(id).0, JobState::Running);
        } else {
            assert_eq!(w.state(id), (JobState::Pending, Reason::JobHeldUser));
        }
    }
}
