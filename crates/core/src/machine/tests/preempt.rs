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

fn mem_request(part: &str, cpus: u32, mem_mb: u64) -> JobSpec {
    JobSpec {
        partitions: vec![part.into()],
        limit: Some(Span::from_secs(600)),
        res: Resources {
            ntasks: Some(1),
            cpus_per_task: Some(cpus),
            mem: Some(MemReq::PerNode(mem_mb)),
            ..Resources::default()
        },
        ..JobSpec::default()
    }
}

fn pinned_request(part: &str, node: &str, cpus: u32, mem_mb: u64) -> JobSpec {
    JobSpec {
        res: Resources {
            nodelist: vec![node.into()],
            ..mem_request(part, cpus, mem_mb).res
        },
        ..mem_request(part, cpus, mem_mb)
    }
}

#[test]
fn cpu_only_suspend_keeps_ram_held_and_refuses_ram_shortage() {
    use crate::job::SuspendCause;

    let mut w = site(Disposition::Suspend, 0);
    let victim = w.submit(mem_request("main", 32, 30_000));
    assert_eq!(w.state(victim).0, JobState::Running);
    assert_eq!(
        w.core.scheduler().free_now(NodeIdx(0)),
        Some(&[0, 19_152][..])
    );

    // Suspending a CPU-only victim frees zero RAM, so a RAM-short job cannot preempt it.
    let ram_short = w.submit(mem_request("urgent", 32, 25_000));
    assert_eq!(w.state(victim).0, JobState::Running);
    assert_eq!(w.state(ram_short).0, JobState::Pending);
    assert_eq!(w.ask(USER, cancel(ram_short)), OK);

    // A CPU-only higher-tier job whose RAM fits suspends the victim in place.
    let high = w.submit(mem_request("urgent", 32, 10_000));
    w.wait(0);
    assert_eq!(w.state(victim).0, JobState::Suspended);
    assert_eq!(
        w.job(victim).effective_suspend_cause(),
        Some(SuspendCause::Preempt)
    );
    assert_eq!(w.state(high).0, JobState::Running);
    assert_eq!(
        w.core.scheduler().free_now(NodeIdx(0)),
        Some(&[0, 9_152][..])
    );
    let run = w.job(victim).run();
    assert!(w.said().contains(&Effect::ToNode(
        NodeIdx(0),
        CtlMsg::Freeze { run, on: true }
    )));
    assert!(w.log.iter().any(|e| matches!(
        e,
        Event::Suspended {
            job,
            cause: Some(SuspendCause::Preempt),
            ..
        } if *job == victim
    )));

    // Completing the high-tier job automatically resumes the suspended victim.
    w.done(high);
    assert_eq!(w.state(victim).0, JobState::Running);
    assert_eq!(w.job(victim).suspend_cause, None);
    assert_eq!(
        w.core.scheduler().free_now(NodeIdx(0)),
        Some(&[0, 19_152][..])
    );
    assert!(w.said().contains(&Effect::ToNode(
        NodeIdx(0),
        CtlMsg::Freeze { run, on: false }
    )));
}

#[test]
fn exclusive_job_is_refused_while_cpu_released_owner_holds_zero_mem() {
    use crate::job::SuspendCause;

    let mut w = site(Disposition::Suspend, 0);
    // Victim holds all 16 cores and 0 MB memory.
    let victim = w.submit(mem_request("main", 32, 0));
    assert_eq!(w.state(victim).0, JobState::Running);

    // High-tier job takes only 8 cores (16 CPUs), leaving 8 cores and all RAM free.
    let high = w.submit(mem_request("urgent", 16, 0));
    w.wait(0);
    assert_eq!(w.state(victim).0, JobState::Suspended);
    assert_eq!(
        w.job(victim).effective_suspend_cause(),
        Some(SuspendCause::Preempt)
    );
    assert_eq!(w.state(high).0, JobState::Running);

    // Even if `high` is only half the node, an exclusive requester must stay pending.
    let excl = w.submit(JobSpec {
        res: Resources {
            exclusive: true,
            ..mem_request("urgent", 16, 0).res
        },
        ..mem_request("urgent", 16, 0)
    });
    assert_eq!(w.state(excl).0, JobState::Pending);
    assert_eq!(w.state(victim).0, JobState::Suspended);
}

#[test]
fn gpu_and_non_suspendable_victims_are_never_suspended() {
    let mut cfg = config(1);
    cfg.gres_types.push("gpu".into());
    cfg.nodes[0].devices.push(DeviceConfig {
        kind: "gpu".into(),
        model: None,
        file: Some("/dev/nvidia0".into()),
        units: 1,
        shared_as: None,
    });
    cfg.params.preempt_type = PreemptType::Partition;
    cfg.partitions[0].preempt = Disposition::Suspend;
    let mut high = PartitionConfig::simple("urgent", vec!["n0".into()]);
    high.default = false;
    high.priority_tier = 2;
    cfg.partitions.push(high);

    let mut w = World::with(cfg);
    let mut gpu_spec = mem_request("main", 32, 1024);
    gpu_spec.res.gres.push(GresReq {
        kind: "gpu".into(),
        model: None,
        count: 1,
        per: Per::Node,
    });
    let gpu_job = w.submit(gpu_spec);
    assert_eq!(w.state(gpu_job).0, JobState::Running);

    let cpu_urgent = w.submit(mem_request("urgent", 32, 1024));
    assert_eq!(w.state(gpu_job).0, JobState::Running);
    assert_eq!(w.state(cpu_urgent).0, JobState::Pending);

    // save_and_yield jobs must also never be suspended.
    let mut w = site(Disposition::Suspend, 0);
    let yielding = w.submit(JobSpec {
        save_and_yield: true,
        ..mem_request("main", 32, 1024)
    });
    let urgent = w.submit(mem_request("urgent", 32, 1024));
    assert_eq!(w.state(yielding).0, JobState::Running);
    assert_eq!(w.state(urgent).0, JobState::Pending);
}

#[test]
fn exit_while_preempt_suspended_never_double_frees_cores() {
    let mut w = site(Disposition::Suspend, 0);
    let victim = w.submit(mem_request("main", 32, 2_048));
    let high = w.submit(mem_request("urgent", 16, 1_024));
    w.wait(0);
    assert_eq!(w.state(victim).0, JobState::Suspended);
    assert_eq!(w.state(high).0, JobState::Running);
    assert_eq!(
        w.core.scheduler().free_now(NodeIdx(0)),
        Some(&[8, 49_152 - 3_072][..])
    );

    // Victim exits while its cores are released: only memory returns, never its cores.
    w.done(victim);
    assert_eq!(w.state(victim).0, JobState::Completed);
    assert_eq!(
        w.core.scheduler().free_now(NodeIdx(0)),
        Some(&[8, 49_152 - 1_024][..])
    );

    w.done(high);
    assert_eq!(
        w.core.scheduler().free_now(NodeIdx(0)),
        Some(&[16, 49_152][..])
    );
}

#[test]
fn admin_suspend_never_auto_resumes_and_legacy_defaults_to_admin() {
    use crate::job::SuspendCause;

    let mut w = site(Disposition::Suspend, 0);
    let id = w.submit(mem_request("main", 32, 1_024));
    assert_eq!(
        w.ask(
            ROOT,
            Request::Suspend {
                jobs: sel(id),
                on: true
            }
        ),
        OK
    );
    assert_eq!(w.state(id).0, JobState::Suspended);
    assert_eq!(w.job(id).suspend_cause, Some(SuspendCause::Admin));
    assert_eq!(
        w.core.scheduler().free_now(NodeIdx(0)),
        Some(&[0, 49_152 - 1_024][..])
    );
    w.wait(120);
    assert_eq!(w.state(id).0, JobState::Suspended);

    // Legacy snapshot with suspended = Some(_) and suspend_cause = None defaults to Admin.
    let mut legacy_state = w.core.state().clone();
    let cfg = w.core.config().clone();
    legacy_state.jobs.get_mut(id).unwrap().suspend_cause = None;
    assert_eq!(
        legacy_state.jobs.get(id).unwrap().effective_suspend_cause(),
        Some(SuspendCause::Admin)
    );
    let mut recovered = Core::new(cfg, legacy_state, Time(w.now));
    recovered.settle(Time(w.now + 60_000));
    assert_eq!(
        recovered.state().jobs.get(id).unwrap().state,
        JobState::Suspended
    );
}

#[test]
fn preempt_to_admin_while_released_to_admin_stays_frozen() {
    use crate::job::SuspendCause;

    let mut w = site(Disposition::Suspend, 0);
    let victim = w.submit(mem_request("main", 32, 1_024));
    let high = w.submit(mem_request("urgent", 32, 1_024));
    w.wait(0);
    assert_eq!(
        w.job(victim).effective_suspend_cause(),
        Some(SuspendCause::Preempt)
    );

    // Admin cannot resume while original cores are still occupied by `high`.
    assert_eq!(
        failed(&w.ask(
            ROOT,
            Request::Suspend {
                jobs: sel(victim),
                on: false
            }
        )),
        Some(ErrorCode::JobState)
    );

    // Admin pins the preempt-suspended victim: Preempt -> AdminWhileReleased.
    assert_eq!(
        w.ask(
            ROOT,
            Request::Suspend {
                jobs: sel(victim),
                on: true
            }
        ),
        OK
    );
    assert_eq!(
        w.job(victim).effective_suspend_cause(),
        Some(SuspendCause::AdminWhileReleased)
    );
    assert!(w.log.iter().any(|e| matches!(
        e,
        Event::SuspendUpdated {
            job,
            cause: SuspendCause::AdminWhileReleased,
            ..
        } if *job == victim
    )));

    // Still cannot resume while `high` occupies the original cores.
    assert_eq!(
        failed(&w.ask(
            ROOT,
            Request::Suspend {
                jobs: sel(victim),
                on: false
            }
        )),
        Some(ErrorCode::JobState)
    );

    // Once `high` finishes, victim reclaims its cores and stays frozen as Admin.
    w.said();
    w.done(high);
    assert_eq!(w.state(victim).0, JobState::Suspended);
    assert_eq!(
        w.job(victim).effective_suspend_cause(),
        Some(SuspendCause::Admin)
    );
    let run = w.job(victim).run();
    assert!(!w.said().contains(&Effect::ToNode(
        NodeIdx(0),
        CtlMsg::Freeze { run, on: false }
    )));
    assert_eq!(
        w.core.scheduler().free_now(NodeIdx(0)),
        Some(&[0, 49_152 - 1_024][..])
    );

    // Explicit admin resume now succeeds.
    assert_eq!(
        w.ask(
            ROOT,
            Request::Suspend {
                jobs: sel(victim),
                on: false
            }
        ),
        OK
    );
    assert_eq!(w.state(victim).0, JobState::Running);
    assert_eq!(w.job(victim).suspend_cause, None);
}

#[test]
fn gang_rotation_barrier_prevents_starvation_across_multi_node_overlap() {
    let mut cfg = config(2);
    cfg.params.preempt_type = PreemptType::Partition;
    cfg.params.preempt_gang = true;
    cfg.params.scheduler_time_slice = Span::from_secs(30);
    cfg.partitions[0].preempt = Disposition::Suspend;
    cfg.partitions[0].preempt_gang = true;
    let mut high = PartitionConfig::simple("urgent", vec!["n0".into(), "n1".into()]);
    high.default = false;
    high.priority_tier = 2;
    high.preempt = Disposition::Suspend;
    high.preempt_gang = true;
    cfg.partitions.push(high);

    let mut w = World::with(cfg);
    // `oldest` spans both nodes (16 cores each).
    let two_node = JobSpec {
        partitions: vec!["main".into()],
        limit: Some(Span::from_secs(600)),
        res: Resources {
            min_nodes: 2,
            max_nodes: Some(2),
            ntasks: Some(2),
            cpus_per_task: Some(32),
            mem: Some(MemReq::PerNode(1_024)),
            ..Resources::default()
        },
        ..JobSpec::default()
    };
    let oldest = w.submit(two_node);
    assert_eq!(w.state(oldest).0, JobState::Running);

    w.wait(10);
    // `first_hi` (8 cores on n0) suspend-preempts `oldest` at t = 10; `younger` (8 cores on n0) starts beside it.
    let first_hi = w.submit(pinned_request("urgent", "n0", 16, 1_024));
    w.wait(0);
    let younger = w.submit(pinned_request("main", "n0", 16, 1_024));
    assert_eq!(w.state(oldest).0, JobState::Suspended);
    assert_eq!(w.state(first_hi).0, JobState::Running);
    assert_eq!(w.state(younger).0, JobState::Running);

    // `other_node` (16 cores on n1) starts at t = 15, slice due at t = 45.
    w.wait(5);
    let other_node = w.submit(pinned_request("urgent", "n1", 32, 1_024));
    assert_eq!(w.state(other_node).0, JobState::Running);

    // `second_hi` (8 cores on n0) suspend-preempts `younger` at t = 20.
    w.wait(5);
    let second_hi = w.submit(pinned_request("urgent", "n0", 16, 1_024));
    w.wait(0);
    assert_eq!(w.state(younger).0, JobState::Suspended);
    assert_eq!(w.state(second_hi).0, JobState::Running);

    // Both n0 jobs finish early at t = 25, freeing n0 while `other_node` still holds n1.
    // `younger` must NOT jump ahead of oldest-waiting barrier target `oldest`.
    w.wait(5);
    w.done(first_hi);
    w.done(second_hi);
    assert_eq!(w.state(oldest).0, JobState::Suspended);
    assert_eq!(w.state(younger).0, JobState::Suspended);
    assert_eq!(w.state(other_node).0, JobState::Running);

    // Before `other_node`'s slice ends at t = 45, `oldest` and `younger` wait.
    w.wait(19);
    assert_eq!(w.state(oldest).0, JobState::Suspended);
    assert_eq!(w.state(younger).0, JobState::Suspended);
    assert_eq!(w.state(other_node).0, JobState::Running);

    // At t = 45, `other_node` yields and `oldest` resumes atomically across n0 and n1.
    w.wait(1);
    assert_eq!(w.state(oldest).0, JobState::Running);
    assert_eq!(w.state(other_node).0, JobState::Suspended);
    assert_eq!(w.state(younger).0, JobState::Suspended);

    // At t = 75, `oldest` yields to older `younger` on n0 and disjoint `other_node` on n1.
    w.wait(30);
    assert_eq!(w.state(oldest).0, JobState::Suspended);
    assert_eq!(w.state(younger).0, JobState::Running);
    assert_eq!(w.state(other_node).0, JobState::Running);
}

#[test]
fn qos_preempt_suspend_and_gang_are_accepted() {
    use crate::acct::op::{Entity, Filter, ListOp, Op, Settings};
    use crate::acct::{Enforce, PreemptMode, Preempted};
    use crate::job::SuspendCause;

    let mut cfg = config(1);
    cfg.params.accounting.enforce = Enforce {
        associations: true,
        limits: true,
        qos: true,
        ..Enforce::default()
    };
    cfg.params.preempt_type = PreemptType::Qos;
    cfg.params.preempt_gang = true;
    cfg.params.scheduler_time_slice = Span::from_secs(30);
    let mut w = World::with(cfg);

    let admin = |w: &mut World, op: Op| {
        let req = Request::Account {
            op: Box::new(op),
            commit: true,
        };
        assert!(matches!(w.ask(ROOT, req), Reply::Accounted(Ok(_))));
    };
    admin(
        &mut w,
        Op::AddAccounts {
            names: vec!["sci".into()],
            settings: Settings::default(),
        },
    );
    admin(
        &mut w,
        Op::AddUsers {
            names: vec!["alice".into(), "bob".into()],
            accounts: vec!["sci".into()],
            partitions: Vec::new(),
            settings: Settings::default(),
        },
    );
    admin(
        &mut w,
        Op::AddQos {
            names: vec!["fast".into()],
            settings: Settings::default(),
        },
    );
    admin(
        &mut w,
        Op::Modify {
            entity: Entity::User,
            filter: Filter {
                names: vec!["bob".into()],
                ..Filter::default()
            },
            settings: Box::new(Settings {
                qos: vec![(ListOp::Add, vec!["fast".into()])],
                ..Settings::default()
            }),
        },
    );
    admin(
        &mut w,
        Op::Modify {
            entity: Entity::Qos,
            filter: Filter {
                names: vec!["normal".into()],
                ..Filter::default()
            },
            settings: Box::new(Settings {
                preempt_mode: Some(Some(PreemptMode {
                    action: Preempted::Suspend,
                    gang: true,
                    within: false,
                })),
                ..Settings::default()
            }),
        },
    );
    admin(
        &mut w,
        Op::Modify {
            entity: Entity::Qos,
            filter: Filter {
                names: vec!["fast".into()],
                ..Filter::default()
            },
            settings: Box::new(Settings {
                preempt: vec![(ListOp::Set, vec!["normal".into()])],
                ..Settings::default()
            }),
        },
    );

    let mut alice = Caller::from(cred(USER));
    alice.name = Some("alice".into());
    let mut bob = Caller::from(cred(OTHER));
    bob.name = Some("bob".into());

    let low = match w.ask_as(
        1,
        alice,
        Request::Submit(Box::new(JobSpec {
            qos: Some("normal".into()),
            nice: 20,
            ..mem_request("main", 32, 1_024)
        })),
    ) {
        Reply::Submitted { job, .. } => job,
        other => panic!("low rejected: {other:?}"),
    };
    let high = match w.ask_as(
        2,
        bob,
        Request::Submit(Box::new(JobSpec {
            qos: Some("fast".into()),
            nice: -20,
            ..mem_request("main", 32, 1_024)
        })),
    ) {
        Reply::Submitted { job, .. } => job,
        other => panic!("high rejected: {other:?}"),
    };
    w.wait(0);

    assert_eq!(w.state(low).0, JobState::Suspended);
    assert_eq!(
        w.job(low).effective_suspend_cause(),
        Some(SuspendCause::Preempt)
    );
    assert_eq!(w.state(high).0, JobState::Running);
}
