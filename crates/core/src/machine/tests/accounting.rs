//! Accounts, limits and usage, played against the state machine.

mod accrual;
mod placement;
mod top;

use super::*;
use crate::acct::op::{Entity, Filter, ListOp, Op, Settings};
use crate::acct::{Amount, Count, Enforce, PER_SECOND};

/// The users of these tests. The second has the id of `OTHER`.
const ALICE: (u32, &str) = (USER, "alice");
const BOB: (u32, &str) = (OTHER, "bob");

fn named((uid, name): (u32, &str)) -> Caller {
    let mut who = Caller::from(cred(uid));
    who.name = Some(name.into());
    who
}

fn user(name: &str) -> Filter {
    Filter {
        names: vec![name.into()],
        ..Filter::default()
    }
}

impl World {
    /// A cluster of one node that keeps accounts and holds jobs to their limits, with alice
    /// and bob in the account `sci`. Usage does not decay, so that sums are exact.
    fn accounted() -> Self {
        Self::accounted_by(config(1))
    }

    fn accounted_by(mut cfg: ClusterConfig) -> Self {
        cfg.params.accounting.enforce = Enforce {
            associations: true,
            limits: true,
            ..Enforce::default()
        };
        cfg.params.accounting.half_life = Span(0);
        let mut w = Self::with(cfg);
        w.administer(Op::AddAccounts {
            names: vec!["sci".into()],
            settings: Settings::default(),
        });
        w.administer(Op::AddUsers {
            names: vec![ALICE.1.into(), BOB.1.into()],
            accounts: vec!["sci".into()],
            partitions: Vec::new(),
            settings: Settings::default(),
        });
        w
    }

    fn administer(&mut self, op: Op) {
        let request = Request::Account {
            op: Box::new(op),
            commit: true,
        };
        match self.ask(ROOT, request) {
            Reply::Accounted(Ok(_)) => {}
            other => panic!("not done: {other:?}"),
        }
    }

    /// Changes what `sacctmgr modify` would of a user or an account.
    fn modify(&mut self, entity: Entity, name: &str, settings: Settings) {
        self.administer(Op::Modify {
            entity,
            filter: user(name),
            settings: Box::new(settings),
        });
    }

    fn submit_of(&mut self, who: (u32, &str), spec: JobSpec) -> JobId {
        let request = Request::Submit(Box::new(spec));
        match self.ask_as(1, named(who), request) {
            Reply::Submitted { job, .. } => job,
            other => panic!("not accepted: {other:?}"),
        }
    }

    fn why(&self, id: JobId) -> &'static str {
        self.job(id).reason.name()
    }

    /// What the association of a user has used, in seconds of billing and of processors.
    fn used(&self, user: &str) -> (u128, u128) {
        let view = self.core.accounts_view();
        let assoc = view.accounts.assoc_for("sci", user, "").expect("has one");
        let kept = view.usage.assocs.get(&assoc);
        let billing = kept.map_or(0, |u| u.billing);
        let cpu = kept.and_then(|u| u.tres.get("cpu")).copied().unwrap_or(0);
        (billing / PER_SECOND, cpu / PER_SECOND)
    }
}

fn jobs_at_once(max: Option<u64>) -> Settings {
    Settings {
        counts: vec![(Count::MaxJobs, max)],
        ..Settings::default()
    }
}

fn of_the_group(amount: Amount, tres: &str, max: u64) -> Settings {
    Settings {
        tres: vec![(amount, tres.into(), ListOp::Set, Some(max))],
        ..Settings::default()
    }
}

#[test]
fn qos_preemption_needs_permission_and_honours_the_victims_mode_and_grace() {
    use crate::acct::{PreemptMode, Preempted};
    use crate::cluster::{Disposition, PreemptType};
    for permitted in [false, true] {
        let mut w = World::accounted();
        w.administer(Op::AddQos {
            names: vec!["fast".into()],
            settings: Settings::default(),
        });
        w.modify(
            Entity::User,
            "bob",
            Settings {
                qos: vec![(ListOp::Add, vec!["fast".into()])],
                ..Settings::default()
            },
        );
        w.modify(
            Entity::Qos,
            "normal",
            Settings {
                preempt_mode: Some(Some(PreemptMode {
                    action: Preempted::Requeue,
                    ..PreemptMode::default()
                })),
                grace_secs: Some(Some(32)),
                preempt_exempt_secs: Some(Some(7)),
                ..Settings::default()
            },
        );
        if permitted {
            w.modify(
                Entity::Qos,
                "fast",
                Settings {
                    preempt: vec![(ListOp::Set, vec!["normal".into()])],
                    ..Settings::default()
                },
            );
        }
        let mut cfg = w.core.config().clone();
        cfg.params.accounting.enforce.qos = true;
        cfg.params.preempt_type = PreemptType::Qos;
        cfg.params.preempt_mode = Disposition::Cancel;
        cfg.params.requeue = true;
        w.input(Input::Configured(Box::new(cfg)));
        let old = w.submit_of(
            ALICE,
            JobSpec {
                qos: Some("normal".into()),
                nice: 20,
                ..batch(32)
            },
        );
        let urgent = w.submit_of(
            BOB,
            JobSpec {
                qos: Some("fast".into()),
                ..batch(32)
            },
        );
        assert_eq!(
            w.job(old).alloc.as_ref().unwrap().grace,
            Span::from_secs(32)
        );
        w.wait(6);
        assert_eq!(w.state(old).0, JobState::Running);
        w.wait(1);
        if permitted {
            assert_eq!(w.state(old).0, JobState::Preempted);
            w.report(0, old, NodeEnd::Yielded, 0, 15);
            assert_eq!(w.state(urgent).0, JobState::Running);
            assert_eq!(w.state(old).0, JobState::Pending);
        } else {
            assert_eq!(w.state(old).0, JobState::Running);
            assert_eq!(w.state(urgent).0, JobState::Pending);
        }
    }
}

#[test]
fn strict_submissions_check_account_and_qos_in_each_partition() {
    let mut cfg = config(1);
    cfg.partitions[0].deny_accounts = vec!["sci".into()];
    let mut other = PartitionConfig::simple("other", vec!["n0".into()]);
    other.deny_qos = vec!["normal".into()];
    cfg.partitions.push(other);
    cfg.partitions
        .push(PartitionConfig::simple("open", vec!["n0".into()]));
    let mut w = World::accounted_by(cfg);
    let in_parts = |names: &[&str]| JobSpec {
        partitions: names.iter().map(|n| (*n).into()).collect(),
        ..batch(1)
    };
    let mut strict = |names: &[&str]| {
        w.core
            .never_starts(&named(ALICE), in_parts(names))
            .map(|e| e.code)
    };
    assert_eq!(strict(&["main"]), Some(ErrorCode::InvalidAccount));
    assert_eq!(strict(&["other"]), Some(ErrorCode::InvalidQos));
    assert_eq!(strict(&["main", "other", "open"]), None);
    // Ordinary submissions may still wait for a change of partition policy.
    let job = w.submit_of(ALICE, in_parts(&["main"]));
    assert_eq!(w.state(job), (JobState::Pending, Reason::AccountNotAllowed));
}

#[test]
fn a_job_waits_for_a_limit_and_starts_as_soon_as_it_allows() {
    let mut w = World::accounted();
    w.modify(Entity::User, "alice", jobs_at_once(Some(1)));
    let first = w.submit_of(ALICE, batch(1));
    let second = w.submit_of(ALICE, batch(1));
    assert_eq!(w.state(first).0, JobState::Running);
    assert_eq!(w.state(second).0, JobState::Pending);
    assert_eq!(w.why(second), "AssocMaxJobsLimit");
    // The end of the first one is enough; nothing is polled.
    w.done(first);
    assert_eq!(w.state(second).0, JobState::Running);
    // So is a limit that is raised.
    let third = w.submit_of(ALICE, batch(1));
    assert_eq!(w.why(third), "AssocMaxJobsLimit");
    w.modify(Entity::User, "alice", jobs_at_once(None));
    assert_eq!(w.state(third).0, JobState::Running);
}

#[test]
fn a_job_that_waits_for_a_limit_does_not_hold_up_others() {
    let mut w = World::accounted();
    w.modify(
        Entity::Account,
        "sci",
        of_the_group(Amount::GrpTres, "cpu", 4),
    );
    let first = w.submit_of(ALICE, batch(4));
    let second = w.submit_of(ALICE, batch(4));
    assert_eq!(w.state(first).0, JobState::Running);
    assert_eq!(w.why(second), "AssocGrpCpuLimit");
    // Bob is in the same account, so the same sum holds him.
    let third = w.submit_of(BOB, batch(1));
    assert_eq!(w.why(third), "AssocGrpCpuLimit");
    w.done(first);
    assert_eq!(w.state(second).0, JobState::Running);
    assert_eq!(w.why(third), "AssocGrpCpuLimit");

    // Without the account's limit, bob's job passes alice's, which her own limit holds.
    w.modify(
        Entity::Account,
        "sci",
        Settings {
            tres: vec![(Amount::GrpTres, "cpu".into(), ListOp::Set, None)],
            ..Settings::default()
        },
    );
    w.modify(Entity::User, "alice", jobs_at_once(Some(1)));
    let held = w.submit_of(ALICE, batch(1));
    let passing = w.submit_of(BOB, batch(1));
    assert_eq!(w.why(held), "AssocMaxJobsLimit");
    assert_eq!(w.state(passing).0, JobState::Running);
}

#[test]
fn usage_is_charged_as_a_job_runs_and_kept_when_it_ends() {
    let mut w = World::accounted();
    let job = w.submit_of(ALICE, batch(2));
    w.wait(100);
    assert_eq!(w.used("alice"), (200, 200));
    w.done(job);
    w.wait(100);
    assert_eq!(w.used("alice"), (200, 200));
    assert_eq!(w.used("bob"), (0, 0));
}

#[test]
fn jobs_without_a_time_limit_do_not_overflow_the_sums() {
    let mut w = World::accounted();
    let forever = || JobSpec {
        limit: None,
        ..batch(2)
    };
    let first = w.submit_of(ALICE, forever());
    let second = w.submit_of(ALICE, forever());
    assert_eq!(w.state(second).0, JobState::Running);
    // Each processor of such a job counts for 2^32 - 1 minutes, as Slurm does it.
    let view = w.core.accounts_view();
    let (_, of_root) = view.remaining.first().expect("jobs run");
    assert_eq!(of_root.get("cpu"), Some(&(4 * u64::from(u32::MAX))));
    // A limit on what running jobs still have to use holds a third one.
    w.modify(
        Entity::User,
        "alice",
        of_the_group(Amount::GrpTresRunMins, "cpu", 1000),
    );
    let third = w.submit_of(ALICE, forever());
    assert_eq!(w.why(third), "AssocGrpCPURunMinutesLimit");
    w.done(first);
    w.done(second);
    assert_eq!(w.why(third), "AssocGrpCPURunMinutesLimit");
}

#[test]
fn what_an_account_has_used_goes_with_it_when_it_moves() {
    let mut w = World::accounted();
    w.administer(Op::AddAccounts {
        names: vec!["other".into()],
        settings: Settings::default(),
    });
    let job = w.submit_of(ALICE, batch(2));
    w.wait(100);
    w.done(job);
    let under = |w: &mut World, parent: &str| {
        let settings = Settings {
            parent: Some(parent.into()),
            ..Settings::default()
        };
        w.modify(Entity::Account, "sci", settings);
        let view = w.core.accounts_view();
        ["root", "other", "sci"].map(|account| {
            let assoc = view.accounts.account_assoc(account).expect("has one");
            let kept = view.usage.assocs.get(&assoc);
            kept.map_or(0, |u| u.billing / PER_SECOND)
        })
    };
    assert_eq!(under(&mut w, "other"), [200, 200, 200]);
    assert_eq!(under(&mut w, "root"), [200, 0, 200]);
}

#[test]
fn an_impossible_reserved_array_releases_every_submission_charge() {
    for purge in [None, Some(Span(0)), Some(Span::from_mins(1))] {
        let mut cfg = config(1);
        cfg.partitions[0].qos = Some("queue".into());
        let mut w = World::accounted_by(cfg);
        w.administer(Op::AddQos {
            names: vec!["queue".into()],
            settings: Settings {
                counts: vec![(Count::GrpSubmit, Some(4))],
                ..Settings::default()
            },
        });
        let parent = w.submit_of(ALICE, batch(1));
        w.done(parent);
        let reservation = crate::msg::ReserveSpec {
            name: Some("r".into()),
            start: Some(Time(0)),
            duration: Some(Span::from_mins(60)),
            nodes: Some(vec!["n0".into()]),
            uids: Some(vec![USER]),
            purge_comp: Some(purge),
            ..crate::msg::ReserveSpec::default()
        };
        assert_eq!(
            w.ask(ROOT, Request::Reserve(Box::new(reservation))),
            Reply::Reserved("r".into())
        );
        // The parent completed without the required measurement. The
        // first refresh can cancel the entire array during submission.
        let mut request = killed(array(4, None));
        request.res.reservation = Some("r".into());
        let threshold = crate::outcome::Condition::parse("score.gt.1").unwrap();
        request.dependency =
            after(vec![DepTerm::AfterIf(parent.into(), vec![threshold])]).dependency;
        let first = w.submit_of(ALICE, request);
        for id in first.0..first.0 + 4 {
            assert_eq!(
                w.state(JobId(id)),
                (JobState::Cancelled, Reason::DependencyNeverSatisfied)
            );
        }
        let submitted = w.core.accounts_view().submitted;
        assert!(
            submitted.iter().all(|&(_, n)| n == 0),
            "{purge:?}: {submitted:?}"
        );
        assert_eq!(
            w.core.state().reservations.contains_key("r"),
            purge != Some(Span(0))
        );
        // The very next admission can use the entire quota without a restart.
        let replacement = w.submit_of(
            BOB,
            JobSpec {
                hold: true,
                ..array(4, None)
            },
        );
        w.restart();
        assert_eq!(w.state(replacement).0, JobState::Pending);
        if purge.is_some() {
            w.wait(60);
            assert!(!w.core.state().reservations.contains_key("r"));
        }
    }
}

#[test]
fn removing_an_association_ends_dependent_jobs_only_once() {
    let mut w = World::accounted();
    let first = w.submit_of(
        ALICE,
        JobSpec {
            hold: true,
            ..batch(1)
        },
    );
    let next = w.submit_of(
        ALICE,
        JobSpec {
            kill_on_invalid_dep: Some(true),
            ..after(vec![DepTerm::AfterOk(first.into())])
        },
    );
    w.administer(Op::Remove {
        entity: Entity::User,
        filter: user("alice"),
    });
    assert_eq!(
        w.state(first),
        (JobState::Cancelled, Reason::InvalidAccount)
    );
    assert_eq!(
        w.state(next),
        (JobState::Cancelled, Reason::DependencyNeverSatisfied)
    );
    assert!(
        w.core
            .accounts_view()
            .submitted
            .iter()
            .all(|&(_, n)| n == 0)
    );
}

#[test]
fn an_old_job_cannot_be_requeued_under_a_recreated_association() {
    let mut w = World::accounted();
    let job = w.submit_of(ALICE, batch(1));
    w.done(job);
    w.administer(Op::Remove {
        entity: Entity::User,
        filter: user("alice"),
    });
    w.administer(Op::AddUsers {
        names: vec!["alice".into()],
        accounts: vec!["sci".into()],
        partitions: Vec::new(),
        settings: Settings::default(),
    });
    let requeue = Request::Requeue {
        jobs: sel(job),
        hold: false,
        incomplete: false,
    };
    assert_eq!(
        failed(&w.ask(USER, requeue)),
        Some(ErrorCode::InvalidAccount)
    );
    assert_eq!(w.state(job).0, JobState::Completed);
    w.submit_of(ALICE, batch(1));
}

/// Two partitions of one node each. The second allows just one outstanding job.
fn with_side_partition() -> World {
    let mut cfg = config(2);
    cfg.partitions[0].nodes = vec!["n0".into()];
    let mut side = PartitionConfig::simple("side", vec!["n1".into()]);
    side.qos = Some("side".into());
    cfg.partitions.push(side);
    let mut w = World::accounted_by(cfg);
    w.administer(Op::AddQos {
        names: vec!["side".into()],
        settings: Settings {
            counts: vec![(Count::GrpSubmit, Some(1))],
            ..Settings::default()
        },
    });
    w
}

#[test]
fn undo_rechecks_submit_limits_and_restores_the_charge_once() {
    let mut w = with_side_partition();
    let side = JobSpec {
        hold: true,
        partitions: vec!["side".into()],
        ..batch(1)
    };
    let job = w.submit_of(ALICE, side.clone());
    w.ask(USER, cancel(job));
    let next = w.submit_of(BOB, side.clone());
    let restore = || Request::Undo(sel(job));
    let Reply::Undone {
        back,
        failed: errors,
    } = w.ask(USER, restore())
    else {
        panic!("expected an undo reply");
    };
    assert_eq!(back, []);
    assert_eq!(errors[0].1.code, ErrorCode::AccountingPolicy);
    w.ask(OTHER, cancel(next));
    assert!(matches!(w.ask(USER, restore()), Reply::Undone { back, .. } if back.len() == 1));
    w.restart();
    let ask = Request::Submit(Box::new(side.clone()));
    assert_eq!(
        failed(&w.ask_as(1, named(BOB), ask)),
        Some(ErrorCode::AccountingPolicy)
    );
    w.ask(USER, cancel(job));
    w.submit_of(BOB, side);
}

#[test]
fn undo_cannot_revive_a_deleted_association() {
    let mut w = World::accounted();
    let job = w.submit_of(
        ALICE,
        JobSpec {
            hold: true,
            ..batch(1)
        },
    );
    w.ask(USER, cancel(job));
    w.administer(Op::Remove {
        entity: Entity::User,
        filter: user("alice"),
    });
    let Reply::Undone { back, failed } = w.ask(USER, Request::Undo(sel(job))) else {
        panic!("expected an undo reply");
    };
    assert_eq!(back, []);
    assert_eq!(failed[0].1.code, ErrorCode::InvalidAccount);
    assert_eq!(w.state(job).0, JobState::Cancelled);
}

#[test]
fn a_reservation_moves_a_waiting_job_between_partition_limits() {
    let mut w = with_side_partition();
    let reservation = crate::msg::ReserveSpec {
        name: Some("r".into()),
        start: Some(Time(0)),
        duration: Some(Span::from_mins(60)),
        nodes: Some(vec!["n1".into()]),
        uids: Some(vec![USER]),
        ..crate::msg::ReserveSpec::default()
    };
    assert_eq!(
        w.ask(ROOT, Request::Reserve(Box::new(reservation))),
        Reply::Reserved("r".into())
    );
    let id = w.submit_of(
        ALICE,
        JobSpec {
            partitions: vec!["main".into(), "side".into()],
            hold: true,
            ..batch(1)
        },
    );
    let move_to = |name| Request::Update {
        jobs: JobSel::job(id),
        changes: vec![JobChange::Reservation(name)],
    };
    assert_eq!(w.ask(USER, move_to(Some("r".into()))), OK);
    let side = JobSpec {
        partitions: vec!["side".into()],
        ..batch(1)
    };
    let request = Request::Submit(Box::new(side.clone()));
    assert_eq!(
        failed(&w.ask_as(1, named(BOB), request)),
        Some(ErrorCode::AccountingPolicy)
    );
    assert_eq!(w.ask(USER, move_to(None)), OK);
    w.submit_of(BOB, side);
}

#[test]
fn a_job_counts_in_the_partition_it_runs_in() {
    let mut w = with_side_partition();
    // The first node is full, so the job that may run in either goes to the second.
    w.submit_of(ALICE, batch(32));
    let either = JobSpec {
        partitions: vec!["main".into(), "side".into()],
        ..batch(1)
    };
    let job = w.submit_of(BOB, either);
    assert_eq!(w.state(job).0, JobState::Running);
    let to_side = JobSpec {
        partitions: vec!["side".into()],
        ..batch(1)
    };
    let request = Request::Submit(Box::new(to_side.clone()));
    match w.ask_as(1, named(BOB), request) {
        Reply::Refused(e) => assert_eq!(e.code, ErrorCode::AccountingPolicy),
        other => panic!("accepted: {other:?}"),
    }
    w.report(1, job, NodeEnd::Ended, 0, 0);
    w.submit_of(BOB, to_side);
}

#[test]
fn an_owner_waiting_for_a_guest_counts_for_exactly_its_place() {
    let mut cfg = config(1);
    let mut spare = PartitionConfig::simple("spare", vec!["n0".into()]);
    spare.sharing.spare = true;
    cfg.partitions.push(spare);
    let mut w = World::accounted_by(cfg);
    w.modify(
        Entity::Qos,
        "normal",
        of_the_group(Amount::MaxTresPu, "cpu", 22),
    );
    let guest = JobSpec {
        partitions: vec!["spare".into()],
        ..batch(20)
    };
    let guest = w.submit_of(BOB, guest);
    let owner = w.submit_of(ALICE, batch(20));
    let place = w
        .core
        .scheduler()
        .arrival(owner)
        .expect("waiting for the guest");
    assert_eq!(place.alloc.nodes[0].cpus, 20);
    let fits = w.submit_of(ALICE, batch(2));
    assert_eq!(w.state(fits).0, JobState::Running);
    let over = w.submit_of(ALICE, batch(2));
    assert_eq!(w.why(over), "QOSMaxCpuPerUserLimit");
    w.report(0, guest, NodeEnd::Yielded, 0, 15);
    assert!(w.core.scheduler().arrival(owner).is_none());
    assert_eq!(w.state(owner).0, JobState::Running);
    assert_eq!(w.why(over), "QOSMaxCpuPerUserLimit");
}

#[test]
fn a_job_waiting_for_minutes_starts_the_moment_usage_has_decayed_enough() {
    let w = World::accounted();
    let mut cfg = w.core.config().clone();
    cfg.params.accounting.half_life = Span::from_secs(100);
    let mut w = w.reconfigure(cfg, false);
    let job = w.submit_of(ALICE, batch(2));
    w.wait(60);
    w.done(job);
    // 98 seconds of processors are used, and a minute is allowed: 71 s of decay.
    w.modify(
        Entity::User,
        "alice",
        of_the_group(Amount::GrpTresMins, "cpu", 1),
    );
    let next = w.submit_of(ALICE, batch(1));
    assert_eq!(w.why(next), "AssocGrpCPUMinutesLimit");
    w.wait(70);
    assert_eq!(w.state(next).0, JobState::Pending);
    w.wait(2);
    assert_eq!(w.state(next).0, JobState::Running);
}
