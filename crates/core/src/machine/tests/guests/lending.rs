//! What jobs lend to guests, GPU memory above all, and what becomes of GPUs that are left idle.

use super::*;
use crate::msg::{GpuMem, GpuReport, GpuState, GpuUse};

const GB: u64 = 1024;

/// How many seconds a job has to run before it lends GPU memory.
const LONG_ENOUGH: i64 = 300;

impl World {
    /// What the first node measured: GB in use by nobody it knows, and by each job now and at
    /// most.
    fn measured(&mut self, others: u64, quiet: bool, jobs: &[(JobId, u64, u64)]) {
        self.measured_on(0, others, quiet, jobs);
    }

    fn measured_on(&mut self, node: u32, others: u64, quiet: bool, jobs: &[(JobId, u64, u64)]) {
        let runs = jobs.iter().map(|(id, now, most)| GpuUse {
            run: self.job(*id).run(),
            memory: vec![GpuMem {
                device: 0,
                used_mb: now * GB,
                peak_mb: most * GB,
            }],
            busy: 0,
            idle: Span(0),
            frozen: false,
        });
        let report = GpuReport {
            runs: runs.collect(),
            devices: vec![Some(GpuState {
                mem_mb: 96 * GB,
                used_mb: (others + jobs.iter().map(|j| j.1).sum::<u64>()) * GB,
                quiet,
                ..GpuState::default()
            })],
        };
        self.input(Input::Node {
            conn: ConnId(100 + u64::from(node)),
            node: NodeIdx(node),
            msg: NodeMsg::Gpus(Box::new(report)),
        });
    }

    /// Jobs of the lending partition do not lend any more.
    fn stop_lending(&mut self) {
        let mut cfg = self.core.config().clone();
        cfg.partitions[1].sharing.lend = false;
        self.said();
        self.input(Input::Configured(Box::new(cfg)));
    }
}

#[test]
fn a_nodes_emergency_reclaim_opens_only_the_current_guests_checkpoint_window() {
    use crate::work::Update;
    let mut w = inns(2);
    let id = w.submit(JobSpec {
        save_and_yield: true,
        requeue: Some(true),
        ..job("spare", 2, 68)
    });
    let run = w.job(id).run();
    let node = w.job(id).alloc.as_ref().unwrap().nodes[0].node.0;
    let reclaim = |w: &mut World, n| {
        w.input(Input::Node {
            conn: ConnId(100 + u64::from(n)),
            node: NodeIdx(n),
            msg: NodeMsg::Reclaim(run),
        });
    };
    let save = || Request::Work {
        run,
        update: Update::Checkpoint("confirmed".into()),
    };
    reclaim(&mut w, 1 - node);
    assert_eq!(failed(&w.ask(USER, save())), Some(ErrorCode::JobState));
    reclaim(&mut w, node);
    assert_eq!(w.ends(), [(id, EndCause::Yield)]);
    reclaim(&mut w, node);
    assert_eq!(w.ends(), []);
    assert_eq!(w.ask(USER, save()), OK);
    w.restart();
    w.report(node, id, NodeEnd::Yielded, 0, 0);
    assert_eq!(w.job(id).attempt, 1);
    reclaim(&mut w, node);
    assert!(w.job(id).ending.is_none());
    assert_eq!(failed(&w.ask(USER, save())), Some(ErrorCode::JobState));
    assert_eq!(
        w.job(id)
            .work
            .as_ref()
            .unwrap()
            .checkpoint
            .as_ref()
            .unwrap()
            .id,
        "confirmed"
    );
}

#[test]
fn reported_freezes_and_operator_suspension_pause_one_clock_through_recovery() {
    let mut w = inn();
    let id = w.submit(JobSpec {
        save_and_yield: true,
        stall_after: Some(Span::from_secs(10)),
        ..job("spare", 2, 96)
    });
    let run = w.job(id).run();
    let report = |w: &mut World, frozen| {
        let use_now = GpuUse {
            run,
            memory: vec![],
            busy: 0,
            idle: Span(0),
            frozen,
        };
        let report = GpuReport {
            devices: vec![None],
            runs: vec![use_now],
        };
        w.input(Input::Node {
            conn: ConnId(100),
            node: NodeIdx(0),
            msg: NodeMsg::Gpus(Box::new(report)),
        });
    };
    w.wait(3);
    report(&mut w, true);
    w.wait(12);
    w.restart();
    w.wait(6);
    assert_eq!(w.state(id).0, JobState::Running);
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
    w.wait(12);
    report(&mut w, false);
    w.wait(12);
    assert_eq!(
        w.ask(
            ROOT,
            Request::Suspend {
                jobs: sel(id),
                on: false
            }
        ),
        OK
    );
    // Even a rejected second resume must leave the stall timer armed.
    assert_eq!(
        failed(&w.ask(
            ROOT,
            Request::Suspend {
                jobs: sel(id),
                on: false
            }
        )),
        Some(ErrorCode::JobState)
    );
    w.wait(6);
    assert_eq!(w.state(id).0, JobState::Running);
    w.wait(1);
    assert_eq!(w.state(id).0, JobState::Preempted);
}

#[test]
fn a_partition_that_requires_exclusive_nodes_never_lends() {
    let mut cfg = inn().core.config().clone();
    cfg.partitions[1].exclusive = true;
    let mut w = World::with(cfg);
    let owner = w.submit(job("lending", 2, 96));
    let guest = w.submit(job("spare", 2, 8));
    w.wait(LONG_ENOUGH);
    w.measured(0, true, &[(owner, 1, 1)]);
    assert_eq!(w.state(guest).0, JobState::Pending);
    w.restart();
    w.measured(0, true, &[(owner, 1, 1)]);
    assert_eq!(w.state(guest).0, JobState::Pending);
    w.done(owner);
    assert_eq!(w.state(guest).0, JobState::Running);
}

#[test]
fn stale_or_duplicate_samples_cannot_inflate_a_loan() {
    for duplicate in [false, true] {
        let mut w = inn();
        let departed = w.submit(job("lending", 2, 96));
        w.done(departed);
        let owner = w.submit(job("lending", 2, 96));
        w.wait(LONG_ENOUGH);
        let guest = w.submit(job("spare", 2, 70));
        // 36 GiB used, including 18 GiB not attributable to a current owner.
        // Mistaking the second entry for another owner makes 74 GiB appear free.
        let second = if duplicate { owner } else { departed };
        w.measured(0, true, &[(owner, 18, 18), (second, 18, 18)]);
        assert_eq!(w.state(guest).0, JobState::Pending);
        w.measured(0, true, &[(owner, 18, 18)]);
        assert_eq!(w.state(guest).0, JobState::Running);
    }
}

#[test]
fn a_reconnected_node_has_to_measure_again() {
    let mut w = inn();
    let id = w.submit(job("lending", 2, 96));
    w.wait(LONG_ENOUGH);
    w.measured(0, true, &[(id, 8, 8)]);
    let run = w.job(id).run();
    w.lose(0);
    w.hello(0, &[run], Vec::new());
    let guest = w.submit(job("spare", 2, 70));
    assert_eq!(w.state(guest).0, JobState::Pending);
    w.measured(0, true, &[(id, 8, 8)]);
    assert_eq!(w.state(guest).0, JobState::Running);
}

#[test]
fn a_fractional_shard_cannot_spend_the_margin() {
    let mut w = inn();
    let owner = w.submit(job("lending", 2, 96));
    w.wait(LONG_ENOUGH);
    let too_much = w.submit(job("spare", 2, 48));
    let fits = w.submit(job("spare", 2, 47));
    // 10,000 MiB split 96 ways, less a 4096 MiB margin and a 912 MiB owner.
    // The old calculation gave 4992 / 104 = 48, which entitles a guest to 5000 MiB.
    let report = GpuReport {
        runs: vec![GpuUse {
            run: w.job(owner).run(),
            memory: vec![GpuMem {
                device: 0,
                used_mb: 912,
                peak_mb: 912,
            }],
            busy: 0,
            idle: Span(0),
            frozen: false,
        }],
        devices: vec![Some(GpuState {
            mem_mb: 10_000,
            used_mb: 912,
            quiet: true,
            ..GpuState::default()
        })],
    };
    w.input(Input::Node {
        conn: ConnId(100),
        node: NodeIdx(0),
        msg: NodeMsg::Gpus(Box::new(report)),
    });
    assert_eq!(w.state(too_much).0, JobState::Pending);
    assert_eq!(w.state(fits).0, JobState::Running);
}

#[test]
fn gpu_memory_is_lent_only_with_consent_and_never_twice() {
    // A job holds 90 units and has used up to 20 GB. A display uses 1 GB, and 4 GB are to stay
    // free, which leaves 71.
    for (part, room) in [("lending", 71), ("main", 6)] {
        let mut w = inn();
        let owner = w.submit(job(part, 2, 90));
        let too_much = w.submit(job("spare", 2, room + 1));
        let fits = w.submit(job("spare", 2, room));
        assert_eq!(w.state(fits).0, JobState::Pending, "nothing measured yet");
        w.wait(LONG_ENOUGH);
        w.measured(1, false, &[(owner, 12, 20)]);
        assert_eq!(w.state(fits).0, JobState::Pending, "the owner computes");
        w.measured(1, true, &[(owner, 12, 20)]);
        assert_eq!(w.state(too_much).0, JobState::Pending, "{part}");
        assert_eq!(w.state(fits).0, JobState::Running, "{part}");
        // It has not touched its memory yet, but it will.
        let next = w.submit(job("spare", 2, 1));
        w.wait(LONG_ENOUGH);
        for used in [0, 10] {
            w.measured(1, true, &[(owner, 12, 20), (fits, used, used)]);
            assert_eq!(w.state(next).0, JobState::Pending, "{part}");
        }
    }
}

/// Shares of a GPU are not enforced unless the administrator says so.
#[test]
fn who_uses_more_than_their_share_counts_with_what_they_use() {
    let mut w = inn();
    let first = w.submit(job("lending", 2, 50));
    w.wait(LONG_ENOUGH);
    // It has just begun, so it counts with 40 GB at least.
    let second = w.submit(job("lending", 2, 40));
    w.measured(0, true, &[(first, 5, 5), (second, 10, 60)]);
    let rooms = |w: &mut World, units: [u32; 2]| {
        units.map(|n| {
            let guest = w.submit(job("spare", 2, n));
            (guest, w.state(guest).0)
        })
    };
    let [(_, too_much), (guest, fits)] = rooms(&mut w, [28, 10]);
    assert_eq!((too_much, fits), (JobState::Pending, JobState::Running));
    // Of the 27 GB, the guest has 10 as it should and 7 more. Then there are 10 left.
    w.measured(0, true, &[(first, 5, 5), (second, 10, 60), (guest, 17, 17)]);
    let [(_, too_much), (_, fits)] = rooms(&mut w, [11, 10]);
    assert_eq!((too_much, fits), (JobState::Pending, JobState::Running));
}

#[test]
fn a_job_lends_no_gpu_memory_before_it_had_time_to_use_it() {
    let mut w = inn();
    let owner = w.submit(job("lending", 2, 90));
    let guest = w.submit(job("spare", 2, 40));
    w.wait(LONG_ENOUGH - 1);
    w.measured(0, true, &[(owner, 0, 0)]);
    assert_eq!(w.state(guest).0, JobState::Pending);
    w.wait(1);
    w.measured(0, true, &[(owner, 0, 0)]);
    assert_eq!(w.state(guest).0, JobState::Running);
}

#[test]
fn a_new_owner_that_does_not_lend_ends_lending_on_its_gpu() {
    let mut w = inn();
    let first = w.submit(job("lending", 2, 90));
    w.wait(LONG_ENOUGH);
    w.measured(0, true, &[(first, 0, 0)]);
    let guest = w.submit(job("spare", 2, 40));
    assert_eq!(w.state(guest).0, JobState::Running);
    let owner = w.submit(job("main", 2, 6));
    assert_eq!(w.state(owner).0, JobState::Pending);
    assert_eq!(w.ends(), [(guest, EndCause::Yield)]);
    w.report(0, guest, NodeEnd::Yielded, 0, 15);
    assert_eq!(w.state(owner).0, JobState::Running);
    assert_eq!(
        w.state(guest).0,
        JobState::Pending,
        "with the old measurement"
    );
    w.measured(0, true, &[(first, 0, 0), (owner, 0, 0)]);
    assert_eq!(w.state(guest).0, JobState::Pending, "with a new one");
}

#[test]
fn guests_leave_what_is_not_lent_any_more() {
    // 28 of 32 threads are lent, so one guest needs some of these and the other does not.
    let mut w = inn();
    let owner = w.submit(job("lending", 28, 0));
    let free = w.submit(job("spare", 4, 0));
    let lent = w.submit(job("spare", 4, 0));
    assert_eq!(w.state(lent).0, JobState::Running);
    w.stop_lending();
    assert_eq!(w.ends(), [(lent, EndCause::Yield)]);
    assert_eq!(w.state(owner).0, JobState::Running);
    assert_eq!(w.state(free).0, JobState::Running);
    w.report(0, lent, NodeEnd::Yielded, 0, 15);
    assert_eq!(w.state(lent).0, JobState::Pending);
    // Whoever is told once is not told again.
    w.stop_lending();
    assert_eq!(w.ends(), []);

    // The owner has never used its units. Without them only the first guest has room, or in the
    // second case either of them.
    for (owned, first, second) in [(90, 4, 40), (60, 20, 20)] {
        let mut w = inn();
        let owner = w.submit(job("lending", 2, owned));
        w.wait(LONG_ENOUGH);
        w.measured(0, true, &[(owner, 0, 0)]);
        let first = w.submit(job("spare", 2, first));
        w.wait(1);
        let second = w.submit(job("spare", 2, second));
        assert_eq!(w.state(second).0, JobState::Running);
        w.stop_lending();
        assert_eq!(w.ends(), [(second, EndCause::Yield)], "{owned}");
        assert_eq!(w.state(first).0, JobState::Running);
    }
}

/// One guest is on two nodes and has to leave because of one of them. On the other there is then
/// room for the one that came after it.
#[test]
fn guests_leave_an_owner_that_is_about_to_end_as_well() {
    // It can take a while until it has ended, for example if its node is cut off, and until then
    // its cores are its own.
    let mut w = inn();
    let owner = w.submit(job("lending", 32, 0));
    let guest = w.submit(job("spare", 4, 0));
    assert_eq!(w.state(guest).0, JobState::Running);
    assert_eq!(w.ask(USER, cancel(owner)), OK);
    assert!(w.job(owner).ending.is_some());
    w.stop_lending();
    assert_eq!(w.ends(), [(guest, EndCause::Yield)]);
}

#[test]
fn nobody_leaves_for_what_another_guest_gives_back() {
    for (crowded, other) in [(0, 1), (1, 0)] {
        let mut w = inns(2);
        let on = |spec: JobSpec, node: u32| {
            let mut spec = spec;
            spec.res.nodelist = vec![format!("n{node}")];
            spec
        };
        for (node, shards) in [(crowded, 70), (other, 50)] {
            let owner = w.submit(on(job("lending", 2, shards), node));
            assert_eq!(w.state(owner).0, JobState::Running);
        }
        w.wait(LONG_ENOUGH);
        for (node, owner) in [(crowded, JobId(1)), (other, JobId(2))] {
            w.measured_on(node, 0, true, &[(owner, 0, 0)]);
        }
        let mut both = job("spare", 2, 30);
        (both.res.min_nodes, both.res.max_nodes) = (2, Some(2));
        both.res.ntasks = Some(2);
        let first = w.submit(both);
        w.wait(1);
        let second = w.submit(on(job("spare", 2, 30), other));
        assert_eq!(w.state(first).0, JobState::Running);
        assert_eq!(w.state(second).0, JobState::Running);
        w.stop_lending();
        assert_eq!(
            w.ends(),
            [(first, EndCause::Yield); 2],
            "crowded: {crowded}"
        );
    }
}

#[test]
fn a_new_owner_that_lends_need_not_wait_for_guests_if_there_is_room_for_all() {
    // The first job uses 10 GB at most, the guest got 40 and 4 are to stay free: 42 are left.
    for (wants, starts) in [(42, true), (43, false)] {
        let mut w = inn();
        let first = w.submit(job("lending", 2, 50));
        w.wait(LONG_ENOUGH);
        w.measured(0, true, &[(first, 10, 10)]);
        let guest = w.submit(job("spare", 2, 40));
        let owner = w.submit(job("lending", 2, wants));
        assert_eq!(w.state(owner).0 == JobState::Running, starts, "{wants}");
        assert_eq!(w.ends().is_empty(), starts, "{wants}");
        if starts {
            // Nothing is left for a third one, neither before nor after the next measurement.
            let third = w.submit(job("lending", 2, 1));
            assert_eq!(w.ends(), [(guest, EndCause::Yield)]);
            assert_eq!(w.state(third).0, JobState::Pending);
        }
    }
}

#[test]
fn an_idle_cooperative_job_saves_then_releases_its_gpu_until_explicit_resume() {
    let mut cfg = inn().core.config().clone();
    cfg.partitions[0].sharing.idle_end = Some(Span::from_mins(60));
    let mut w = World::with(cfg);
    let id = w.submit(JobSpec {
        save_and_yield: true,
        ..job("main", 2, 96)
    });
    let run = w.job(id).run();
    let next = w.submit(job("main", 2, 96));
    let report = GpuReport {
        devices: vec![None],
        runs: vec![GpuUse {
            run,
            memory: vec![],
            busy: 0,
            idle: Span::from_mins(61),
            frozen: false,
        }],
    };
    w.input(Input::Node {
        conn: ConnId(100),
        node: NodeIdx(0),
        msg: NodeMsg::Gpus(Box::new(report)),
    });
    assert_eq!(w.ends(), [(id, EndCause::Yield)]);
    assert_eq!(w.state(next).0, JobState::Pending);
    assert_eq!(
        w.ask(
            USER,
            Request::Work {
                run,
                update: crate::work::Update::Checkpoint("idle-34".into()),
            }
        ),
        OK
    );
    w.restart();
    w.report(0, id, NodeEnd::Yielded, 0, 0);
    assert_eq!(w.state(next).0, JobState::Running);
    w.done(next);
    assert_eq!(w.state(id), (JobState::Pending, Reason::JobHeldUser));
    assert_eq!(w.ask(USER, Request::Release(sel(id))), OK);
    assert!(
        w.said()
            .iter()
            .any(|e| matches!(e, Effect::Launch { info,.. }
        if info.run.job == id && info.resume_from.as_deref() == Some("idle-34")))
    );
}

#[test]
fn an_idle_warning_requires_fresh_unambiguous_reports_and_clears_on_activity() {
    use crate::work::Notice;
    let mut cfg = inns(2).core.config().clone();
    cfg.partitions[0].sharing.idle_warn = Some(Span::from_secs(10));
    cfg.partitions[0].sharing.idle_end = Some(Span::from_secs(30));
    let mut w = World::with(cfg);
    let mut spec = job("main", 1, 50);
    spec.res.min_nodes = 2;
    spec.res.max_nodes = Some(2);
    spec.res.ntasks = Some(2);
    let id = w.submit(spec);
    let run = w.job(id).run();
    let read = |w: &mut World, node: u32, secs, busy, copies| {
        let item = GpuUse {
            run,
            memory: Vec::new(),
            idle: Span::from_secs(secs),
            busy,
            frozen: false,
        };
        let report = GpuReport {
            devices: vec![None],
            runs: vec![item; copies],
        };
        w.input(Input::Node {
            conn: ConnId(100 + u64::from(node)),
            node: NodeIdx(node),
            msg: NodeMsg::Gpus(Box::new(report)),
        });
    };
    let notice = |w: &World| w.job(id).work.as_ref().and_then(|x| x.idle_warning);
    read(&mut w, 0, 20, 0, 1);
    assert_eq!(notice(&w), None);
    read(&mut w, 1, 12, 0, 1);
    read(&mut w, 1, 13, 0, 1);
    assert_eq!(notice(&w).unwrap().observed, Span::from_secs(12));
    assert_eq!(
        w.log
            .iter()
            .filter(|e| matches!(
                e,
                Event::Work {
                    notice: Notice::Idle(_),
                    ..
                }
            ))
            .count(),
        1
    );
    w.restart();
    assert!(notice(&w).is_some());
    read(&mut w, 1, 0, 91, 1);
    assert!(
        notice(&w).is_some(),
        "a disconnected sender cannot clear the warning"
    );
    w.hello(1, &[run], Vec::new());
    read(&mut w, 1, 0, 91, 1);
    assert_eq!(notice(&w), None);
    read(&mut w, 1, 60, 0, 1);
    w.wait(16);
    read(&mut w, 0, 60, 0, 1);
    read(&mut w, 1, 60, 0, 2);
    read(&mut w, 1, 60, 55, 1);
    assert_eq!(notice(&w), None);
    assert!(w.job(id).ending.is_none());
    read(&mut w, 1, 60, 0, 1);
    assert_eq!(w.ends(), [(id, EndCause::GpuIdle); 2]);
}

#[test]
fn a_job_that_leaves_all_its_gpus_idle_is_ended() {
    let mut cfg = inn().core.config().clone();
    let twin = NodeConfig {
        name: "n1".into(),
        ..cfg.nodes[0].clone()
    };
    cfg.nodes.push(twin);
    cfg.partitions[0].nodes.push("n1".into());
    cfg.partitions[0].sharing.idle_end = Some(Span::from_mins(60));
    let mut w = World::with(cfg);
    let mut spec = job("main", 2, 90);
    (spec.res.min_nodes, spec.res.max_nodes) = (2, Some(2));
    spec.res.ntasks = Some(2);
    let id = w.submit(spec);
    let suspend = |on| Request::Suspend { jobs: sel(id), on };
    let idle = |w: &mut World, node: u32, mins: i64| {
        let run = GpuUse {
            run: w.job(id).run(),
            memory: Vec::new(),
            busy: 0,
            idle: Span::from_mins(mins),
            frozen: false,
        };
        let report = GpuReport {
            devices: vec![None],
            runs: vec![run],
        };
        w.input(Input::Node {
            conn: ConnId(100 + u64::from(node)),
            node: NodeIdx(node),
            msg: NodeMsg::Gpus(Box::new(report)),
        });
        w.job(id).ending.is_some()
    };
    assert!(!idle(&mut w, 0, 60), "the other node has not said anything");
    assert!(!idle(&mut w, 1, 59));
    assert_eq!(w.ask(ROOT, suspend(true)), OK);
    assert!(!idle(&mut w, 1, 60), "it cannot use them");
    assert_eq!(w.ask(ROOT, suspend(false)), OK);
    assert!(idle(&mut w, 1, 60));
    assert_eq!(w.ends(), [(id, EndCause::GpuIdle); 2]);
    for node in [0, 1] {
        w.report(node, id, NodeEnd::Ended, 0, 15);
    }
    assert_eq!(w.state(id), (JobState::Timeout, Reason::InactiveLimit));
    assert_eq!(w.job(id).attempt, 0);
}

/// A node that was given up, or a report that was on its way, may still name a run that is
/// over.
#[test]
fn a_run_that_is_over_is_not_ended_again_for_idle_gpus() {
    let mut cfg = inn().core.config().clone();
    cfg.partitions[0].sharing.idle_end = Some(Span::from_mins(60));
    let mut w = World::with(cfg);
    let id = w.submit(job("main", 2, 90));
    let run = w.job(id).run();
    w.report(0, id, NodeEnd::Ended, 0, 0);
    let idle = GpuUse {
        run,
        memory: Vec::new(),
        busy: 0,
        idle: Span::from_mins(60),
        frozen: false,
    };
    let report = GpuReport {
        devices: vec![None],
        runs: vec![idle],
    };
    w.input(Input::Node {
        conn: ConnId(100),
        node: NodeIdx(0),
        msg: NodeMsg::Gpus(Box::new(report)),
    });
    assert_eq!(w.state(id).0, JobState::Completed);
    assert_eq!(w.ends(), []);
}
