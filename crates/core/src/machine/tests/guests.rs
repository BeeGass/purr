//! Jobs of spare partitions: how they come, go and come back.

mod lending;

use super::*;

/// One node with a GPU of 96 GB and as many shares, in a normal, a lending and a spare
/// partition.
fn inn() -> World {
    inns(1)
}

/// So many of these.
fn inns(nodes: u32) -> World {
    let mut cfg = config(nodes);
    for node in &mut cfg.nodes {
        node.devices = vec![DeviceConfig {
            kind: "gpu".into(),
            model: None,
            file: None,
            units: 96,
            shared_as: Some("shard".into()),
        }];
    }
    cfg.gres_types = vec!["gpu".into(), "shard".into()];
    cfg.params.requeue = true;
    let names = cfg.partitions[0].nodes.clone();
    let mut lending = PartitionConfig::simple("lending", names.clone());
    lending.sharing.lend = true;
    let mut spare = PartitionConfig::simple("spare", names);
    spare.sharing.spare = true;
    cfg.partitions.extend([lending, spare]);
    World::with(cfg)
}

fn job(part: &str, cpus: u32, shards: u32) -> JobSpec {
    let mut spec = batch(cpus);
    spec.partitions = vec![part.into()];
    spec.res.gres = vec![GresReq {
        kind: "shard".into(),
        model: None,
        count: shards,
        per: Per::Node,
    }];
    spec
}

/// A guest on two nodes that was told to leave. The first of these has its script.
fn leaving_two_nodes() -> (World, JobId, [u32; 2]) {
    let mut cfg = config(2);
    let mut spare = PartitionConfig::simple("spare", cfg.partitions[0].nodes.clone());
    spare.sharing.spare = true;
    cfg.partitions.push(spare);
    cfg.params.requeue = true;
    let mut w = World::with(cfg);
    let mut spec = job("spare", 20, 0);
    spec.res.gres.clear();
    (spec.res.min_nodes, spec.res.max_nodes) = (2, Some(2));
    spec.res.ntasks = Some(2);
    let guest = w.submit(spec);
    let nodes = &w.job(guest).alloc.as_ref().unwrap().nodes;
    let nodes = [nodes[0].node.0, nodes[1].node.0];
    let mut owner = job("main", 20, 0);
    owner.res.gres.clear();
    w.submit(owner);
    assert_eq!(w.ends(), [(guest, EndCause::Yield); 2]);
    (w, guest, nodes)
}

impl World {
    /// The records written since the last look: job, attempt, state.
    fn records(&mut self) -> Vec<(JobId, u32, JobState)> {
        let said = self.said().into_iter();
        let records = said.filter_map(|e| match e {
            Effect::History(j) => Some((j.id, j.attempt, j.state)),
            _ => None,
        });
        records.collect()
    }

    /// Orders to end jobs since the last look.
    fn ends(&mut self) -> Vec<(JobId, EndCause)> {
        let said = self.said().into_iter();
        let ends = said.filter_map(|e| match e {
            Effect::ToNode(_, CtlMsg::End { run, cause }) => Some((run.job, cause)),
            _ => None,
        });
        ends.collect()
    }
}

#[test]
fn a_guest_of_a_partition_that_is_gone_still_has_its_grace_time() {
    let mut cfg = config(1);
    let mut spare = PartitionConfig::simple("spare", cfg.partitions[0].nodes.clone());
    (spare.sharing.spare, spare.sharing.grace) = (true, Span::from_secs(30));
    let without = cfg.clone();
    cfg.partitions.push(spare);
    let mut w = World::with(cfg);
    let mut wish = job("spare", 32, 0);
    wish.res.gres.clear();
    let guest = w.submit(wish);
    let whole = |mins| JobSpec {
        limit: Some(Span::from_mins(mins)),
        ..batch(32)
    };
    let (first, second) = (w.submit(whole(1)), w.submit(whole(5)));
    assert_eq!(w.ends(), [(guest, EndCause::Yield)]);
    let planned = |w: &World, id| {
        let mut all = w.core.scheduler().planned().iter();
        all.find(|p| p.0 == id).map(|p| p.1.0 / 1000)
    };
    assert_eq!(
        planned(&w, second),
        Some(92),
        "30 to leave, 2 to say so, 60"
    );
    w.input(Input::Configured(Box::new(without)));
    assert_eq!(planned(&w, second), Some(92));
    // Nor does a new controller forget it.
    w.restart();
    assert_eq!(planned(&w, second), Some(92));
    w.report(0, guest, NodeEnd::Yielded, 0, 15);
    assert_eq!(w.state(first).0, JobState::Running);
    assert_eq!(planned(&w, second), Some(60));
    w.restart();
    assert_eq!(w.core.scheduler().patience(), Span(0));
}

#[test]
fn a_launch_that_is_sent_again_says_the_same_about_the_grace_time() {
    let mut cfg = config(1);
    let mut spare = PartitionConfig::simple("spare", cfg.partitions[0].nodes.clone());
    (spare.sharing.spare, spare.sharing.grace) = (true, Span::from_secs(30));
    let without = cfg.clone();
    cfg.partitions.push(spare);
    let mut w = World::with(cfg);
    let mut wish = job("spare", 32, 0);
    wish.res.gres.clear();
    w.submit(wish);
    let grace = |w: &mut World| {
        let mut said = w.said().into_iter();
        said.find_map(|e| match e {
            Effect::Launch { info, .. } => Some(info.sharing.grace),
            _ => None,
        })
    };
    assert_eq!(grace(&mut w), Some(Span::from_secs(30)));
    // The node never got it, and its partition is gone meanwhile.
    w.lose(0);
    w.input(Input::Configured(Box::new(without)));
    w.hello(0, &[], Vec::new());
    assert_eq!(grace(&mut w), Some(Span::from_secs(30)));
}

#[test]
fn a_guest_makes_room_and_comes_back() {
    let mut w = inn();
    let guest = w.submit(job("spare", 20, 0));
    assert!(w.job(guest).alloc.as_ref().unwrap().guest);
    let owner = w.submit(job("main", 20, 0));
    assert_eq!(w.state(owner), (JobState::Pending, Reason::Resources));
    assert_eq!(w.ends(), [(guest, EndCause::Yield)]);
    assert_eq!(w.state(guest).0, JobState::Preempted);
    // Whatever else happens before it is gone, it is told only once.
    let other = w.submit(job("main", 1, 0));
    assert_eq!(w.state(other).0, JobState::Running);
    assert_eq!(w.ends(), []);

    w.report(0, guest, NodeEnd::Yielded, 0, 15);
    assert_eq!(w.state(owner).0, JobState::Running);
    let guest_now = (w.job(guest).attempt, w.state(guest));
    assert_eq!(guest_now, (1, (JobState::Pending, Reason::Resources)));
    assert_eq!(w.records(), [(guest, 0, JobState::Preempted)]);
    w.done(owner);
    assert_eq!(w.state(guest).0, JobState::Running);
}

/// A node does that when GPU memory gets short.
#[test]
fn a_later_node_loss_does_not_rewrite_an_interactive_guests_yield() {
    for end in [NodeEnd::Lost, NodeEnd::BadNode] {
        let mut cfg = config(2);
        cfg.partitions[0].sharing.spare = true;
        let mut w = World::with(cfg);
        let mut spec = srun(1);
        spec.res.min_nodes = 2;
        spec.res.ntasks = Some(2);
        let guest = w.submit(spec);
        w.report(1, guest, NodeEnd::Yielded, 0, 15);
        w.report(0, guest, end, 0, 0);
        assert_eq!(w.state(guest).0, JobState::Preempted);
        assert_eq!(w.job(guest).attempt, 0);
    }
}

#[test]
fn a_guest_that_its_node_sends_away_comes_back() {
    let mut w = inn();
    let guest = w.submit(job("spare", 2, 0));
    w.said();
    w.report(0, guest, NodeEnd::Yielded, 0, 15);
    assert_eq!(w.records(), [(guest, 0, JobState::Preempted)]);
    let guest_now = (w.job(guest).attempt, w.state(guest).0);
    assert_eq!(guest_now, (1, JobState::Running));
}

/// A job that starts ahead of its turn has to be over in time even if a guest that is in its
/// way takes all its grace time and two seconds more.
#[test]
fn the_grace_time_of_guests_is_allowed_for() {
    let mut cfg = inn().core.config().clone();
    cfg.partitions[2].sharing.grace = Span::from_secs(30);
    let mut w = World::with(cfg);
    let limited = |cpus, secs| JobSpec {
        limit: Some(Span::from_secs(secs)),
        ..job("main", cpus, 0)
    };
    w.submit(limited(16, 600));
    let guest = w.submit(job("spare", 16, 0));
    w.submit(limited(32, 60));
    w.submit(limited(16, 569));
    assert_eq!(w.ends(), []);
    w.submit(limited(16, 568));
    assert_eq!(w.ends(), [(guest, EndCause::Yield)]);
}

#[test]
fn an_owner_that_waits_for_guests_keeps_its_place() {
    let mut cfg = inn().core.config().clone();
    cfg.params.weights.age = 1000;
    let mut w = World::with(cfg);
    let guest = w.submit(job("spare", 20, 0));
    w.wait(1);
    let owner = w.submit(job("main", 32, 0));
    // Neither time nor a more important job takes it away.
    let urgent = w.submit_as(
        ROOT,
        JobSpec {
            nice: -1000,
            ..job("main", 32, 0)
        },
    );
    let before = w.job(owner).priority;
    w.wait(3600);
    assert!(w.job(owner).priority > before);
    assert!(w.job(urgent).priority > w.job(owner).priority);
    assert_eq!(w.ends(), [(guest, EndCause::Yield)]);
    w.report(0, guest, NodeEnd::Yielded, 0, 15);
    assert_eq!(w.state(owner).0, JobState::Running);
    // Its time begins when it starts.
    let ends = Time(w.now) + w.job(owner).limit;
    assert_eq!(w.core.scheduler().planned(), [(urgent, ends)]);
}

#[test]
fn an_owner_that_waits_for_guests_can_be_cancelled_or_changed() {
    let mut w = inn();
    let guest = w.submit(job("spare", 20, 0));
    let owner = w.submit(job("main", 20, 0));
    let small = w.submit(job("main", 14, 0));
    assert_eq!(
        w.state(small).0,
        JobState::Pending,
        "what is left is too little"
    );
    let shorter = Request::Update {
        jobs: JobSel::job(owner),
        changes: vec![JobChange::Limit(Span::from_secs(60))],
    };
    assert_eq!(w.ask(USER, shorter), OK);
    assert_eq!(w.state(owner).0, JobState::Pending);
    assert_eq!(w.ask(USER, cancel(owner)), OK);
    assert_eq!(w.state(owner).0, JobState::Cancelled);
    w.report(0, guest, NodeEnd::Yielded, 0, 15);
    assert_eq!(w.state(small).0, JobState::Running);
    assert_eq!(w.state(guest).0, JobState::Pending, "it needs ten cores");
}

#[test]
fn an_owner_does_not_wait_on_a_node_that_is_gone() {
    let mut cfg = inn().core.config().clone();
    let twin = NodeConfig {
        name: "n1".into(),
        ..cfg.nodes[0].clone()
    };
    cfg.nodes.push(twin);
    cfg.partitions[0].nodes.push("n1".into());
    let mut w = World::with(cfg);
    let first = w.submit(job("main", 32, 0));
    let second = w.submit(job("main", 32, 0));
    w.done(first);
    let guest = w.submit(job("spare", 20, 0));
    let owner = w.submit(job("main", 32, 0));
    assert_eq!(w.ends(), [(guest, EndCause::Yield)]);
    w.lose(0);
    w.report(1, second, NodeEnd::Ended, 0, 0);
    assert_eq!(w.state(owner).0, JobState::Running, "on the other node");
}

#[test]
fn a_guest_that_cannot_come_back_is_over() {
    let stay_away = JobSpec {
        requeue: Some(false),
        ..job("spare", 20, 0)
    };
    let interactive = JobSpec {
        kind: JobKind::Run,
        ..job("spare", 20, 0)
    };
    for spec in [stay_away, interactive] {
        let mut w = inn();
        let guest = w.submit(spec);
        w.submit(job("main", 20, 0));
        w.report(0, guest, NodeEnd::Yielded, 0, 15);
        assert_eq!(w.state(guest), (JobState::Preempted, Reason::None));
        assert!(w.job(guest).end.is_some());
    }
}

#[test]
fn a_guest_that_was_over_anyway_keeps_its_result() {
    let mut w = inn();
    let guest = w.submit(job("spare", 20, 0));
    w.submit(job("main", 20, 0));
    // It finished its work just then.
    w.report(0, guest, NodeEnd::Ended, 3, 0);
    assert_eq!(w.state(guest), (JobState::Failed, Reason::NonZeroExitCode));
    assert_eq!(w.job(guest).exit.code, 3);
}

#[test]
fn a_guest_that_is_cancelled_on_its_way_out_does_not_come_back() {
    for gone_before in 0..2 {
        let (mut w, guest, nodes) = leaving_two_nodes();
        for (i, node) in nodes.into_iter().enumerate() {
            if i == gone_before {
                assert_eq!(w.ask(USER, cancel(guest)), OK);
            }
            w.report(node, guest, NodeEnd::Yielded, 0, 15);
        }
        assert_eq!(w.state(guest).0, JobState::Cancelled);
        assert!(w.job(guest).end.is_some());
    }
}

#[test]
fn a_finished_guest_script_is_not_run_again_because_a_node_sent_it_away() {
    let mut cfg = config(2);
    cfg.partitions[0].sharing.spare = true;
    let mut w = World::with(cfg);
    let id = w.submit(JobSpec {
        res: Resources {
            min_nodes: 2,
            max_nodes: Some(2),
            ..batch(1).res
        },
        requeue: Some(true),
        ..batch(1)
    });
    let nodes: Vec<u32> = (w.job(id).alloc.as_ref().unwrap().nodes.iter())
        .map(|n| n.node.0)
        .collect();
    w.report(nodes[0], id, NodeEnd::Ended, 0, 0);
    assert!(w.job(id).is_completing());
    w.report(nodes[1], id, NodeEnd::Yielded, 0, 15);
    assert_eq!(w.state(id).0, JobState::Completed);
    assert_eq!(w.job(id).attempt, 0);
}

#[test]
fn a_restarted_controller_still_knows_its_guests() {
    let mut w = inn();
    let lender = w.submit(job("lending", 32, 0));
    let guest = w.submit(job("spare", 20, 0));
    assert_eq!(
        w.state(guest).0,
        JobState::Running,
        "on cores that are lent"
    );
    w.restart();
    // Nobody else gets the cores of the guest, and what is lent stays lent.
    let more = w.submit(job("spare", 14, 0));
    assert_eq!(w.state(more).0, JobState::Pending);
    let rest = w.submit(job("spare", 12, 0));
    assert_eq!(w.state(rest).0, JobState::Running);

    w.done(lender);
    let owner = w.submit(job("main", 12, 0));
    assert_eq!(w.ends(), [(rest, EndCause::Yield)], "the last to come");
    w.restart();
    // It is on its way, so it is reminded and nobody else has to go.
    assert_eq!(w.state(owner).0, JobState::Pending);
    assert_eq!(w.ends(), [(rest, EndCause::Yield)]);
    w.report(0, rest, NodeEnd::Yielded, 0, 15);
    assert_eq!(w.state(owner).0, JobState::Running);
    assert_eq!(w.state(guest).0, JobState::Running);
}

#[test]
fn a_guest_that_never_reached_its_node_is_not_counted_as_done() {
    let mut w = inn();
    let guest = w.submit(job("spare", 20, 0));
    w.submit(job("main", 20, 0));
    assert_eq!(w.ends(), [(guest, EndCause::Yield)]);
    // The order to launch and the order to leave were both lost with the connection.
    w.lose(0);
    w.hello(0, &[], Vec::new());
    assert_eq!(w.state(guest).0, JobState::Pending, "{:?}", w.job(guest));
    assert_eq!(w.job(guest).attempt, 1);
}

/// The script had ended just before; the other node still had something to kill. It does not
/// matter which node is quicker to say so.
#[test]
fn a_guest_script_that_was_over_is_not_run_again_for_another_node() {
    for script_first in [true, false] {
        let (mut w, guest, [script, other]) = leaving_two_nodes();
        let mut reports = [(script, NodeEnd::Ended, 0), (other, NodeEnd::Yielded, 15)];
        if !script_first {
            reports.reverse();
        }
        for (node, end, signal) in reports {
            w.report(node, guest, end, 0, signal);
        }
        assert_eq!(w.state(guest).0, JobState::Completed, "{:?}", w.job(guest));
        assert_eq!(w.job(guest).attempt, 0);
    }
}

fn yielding_three_nodes() -> (World, JobId, [u32; 3]) {
    let mut cfg = config(3);
    let mut spare = PartitionConfig::simple("spare", cfg.partitions[0].nodes.clone());
    spare.sharing.spare = true;
    cfg.partitions.push(spare);
    cfg.params.requeue = true;
    let mut w = World::with(cfg);
    let mut spec = job("spare", 20, 0);
    spec.res.gres.clear();
    (spec.res.min_nodes, spec.res.max_nodes, spec.res.ntasks) = (3, Some(3), Some(3));
    let guest = w.submit(spec);
    let nodes = &w.job(guest).alloc.as_ref().unwrap().nodes;
    let nodes = [nodes[0].node.0, nodes[1].node.0, nodes[2].node.0];
    let mut owner = job("main", 20, 0);
    owner.res.gres.clear();
    w.submit(owner);
    assert_eq!(w.ends(), [(guest, EndCause::Yield); 3]);
    (w, guest, nodes)
}

/// Exercise all terminal cases of GuestReports.tla. The six permutations of
/// seed 70047331 also have an independent executable Lean classification.
#[test]
fn accounting_contract_guest_reports() -> std::io::Result<()> {
    let orders = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    let mut cases = Vec::new();
    for code in [0, 2] {
        let failure = (JobState::Failed, Reason::NonZeroExitCode);
        let oom = (JobState::OutOfMemory, Reason::OutOfMemory);
        let script = if code == 0 {
            (JobState::Completed, Reason::None)
        } else {
            failure
        };
        for (peer, expected) in [
            (NodeEnd::TimeLimit, (JobState::Timeout, Reason::TimeLimit)),
            (NodeEnd::OutOfMemory, oom),
            (NodeEnd::ShardLimit, oom),
            (NodeEnd::BadJob, failure),
            (NodeEnd::Yielded, script),
        ] {
            for order in orders {
                let (mut w, guest, nodes) = yielding_three_nodes();
                let reports = [
                    (NodeEnd::Ended, code, 0),
                    (NodeEnd::Yielded, 0, 15),
                    (peer, 0, 15),
                ];
                for idx in order {
                    let (end, exit, signal) = reports[idx];
                    w.report(nodes[idx], guest, end, exit, signal);
                }
                assert_eq!(
                    (w.state(guest), w.job(guest).attempt),
                    (expected, 0),
                    "order {order:?}, exit {code}, peer {peer:?}"
                );
                assert_eq!(w.records(), [(guest, 0, expected.0)]);
                if code == 2 && peer == NodeEnd::TimeLimit {
                    let sequence = order.map(|idx| ["E", "Y", "T"][idx]).join(" ");
                    cases.push((
                        format!("guest-reports {sequence}"),
                        w.state(guest).0.name().into(),
                    ));
                }
            }
        }
    }
    assert_eq!(cases.len(), 6);
    lean::compare(&cases)
}

#[test]
fn a_guest_lost_with_its_node_on_the_way_out_is_not_counted_as_done() {
    let mut w = inn();
    let guest = w.submit(job("spare", 20, 0));
    w.submit(job("main", 20, 0));
    w.report(0, guest, NodeEnd::Lost, 0, 0);
    assert_eq!(w.state(guest).0, JobState::Pending, "{:?}", w.job(guest));
    assert_eq!(w.job(guest).attempt, 1);
}

#[test]
fn a_guest_whose_client_goes_while_it_is_leaving_is_not_counted_as_done() {
    let mut w = inn();
    let mut spec = srun(20);
    spec.partitions = vec!["spare".into()];
    w.ask_on(5, USER, Request::Submit(Box::new(spec)));
    let guest = JobId(1);
    w.submit(job("main", 20, 0));
    assert_eq!(w.ends(), [(guest, EndCause::Yield)]);
    w.report(0, guest, NodeEnd::ClientGone, 0, 15);
    assert_eq!(w.state(guest).0, JobState::Preempted, "{:?}", w.job(guest));
}

#[test]
fn a_guest_past_its_limit_is_still_told_to_leave() {
    let mut w = inn();
    let guest = w.submit(job("spare", 20, 0));
    // Its node has yet to end it when the controller starts again.
    w.wait(700);
    w.restart();
    let run = w.job(guest).run();
    w.hello(0, &[run], Vec::new());
    w.said();
    w.submit(job("main", 20, 0));
    assert_eq!(w.ends(), [(guest, EndCause::Yield)]);
}

/// It does not matter whether the whole array is named or one of its tasks.
#[test]
fn a_lowered_array_limit_takes_back_places_that_are_waited_for() {
    let one = |task| crate::spec::TaskRange {
        first: task,
        last: task,
        step: 1,
    };
    for named in [None, Some(0), Some(1)] {
        let mut w = inn();
        let guest = w.submit(job("spare", 30, 0));
        let mut spec = array(2, Some(2));
        spec.partitions = vec!["main".into()];
        spec.res = job("main", 16, 0).res;
        spec.res.gres.clear();
        let first = w.submit(spec);
        let both = [first, JobId(first.0 + 1)];
        assert_eq!(w.ends(), [(guest, EndCause::Yield)]);
        let waits = both.map(|id| w.core.scheduler().is_arriving(id));
        assert_eq!(waits, [true, true]);
        let jobs = JobSel {
            job: first,
            tasks: named.map(|task| vec![one(task)]),
        };
        let changes = vec![JobChange::Throttle(1)];
        assert_eq!(w.ask(USER, Request::Update { jobs, changes }), OK);
        w.report(0, guest, NodeEnd::Yielded, 0, 15);
        let runs = both.map(|id| w.state(id).0 == JobState::Running);
        assert_eq!(runs.iter().filter(|r| **r).count(), 1, "{named:?}");
    }
}

/// The script's node or the other one may be the one that needs its memory back.
#[test]
fn a_cancelled_guest_that_a_node_sent_away_does_not_come_back() {
    for first in [0, 1] {
        let mut cfg = config(2);
        cfg.partitions[0].sharing.spare = true;
        let mut w = World::with(cfg);
        let mut spec = batch(1);
        (spec.res.min_nodes, spec.res.max_nodes, spec.res.ntasks) = (2, Some(2), Some(2));
        let id = w.submit(spec);
        let nodes = &w.job(id).alloc.as_ref().unwrap().nodes;
        let nodes = [nodes[0].node.0, nodes[1].node.0];
        w.report(nodes[first], id, NodeEnd::Yielded, 0, 15);
        assert_eq!(w.ask(USER, cancel(id)), OK);
        w.report(nodes[1 - first], id, NodeEnd::Ended, 0, 15);
        assert_eq!(
            w.state(id).0,
            JobState::Cancelled,
            "{first}: {:?}",
            w.job(id)
        );
    }
}

/// Told to leave, then abandoned, or abandoned and then sent away by the node itself.
#[test]
fn a_job_that_leaves_after_its_client_has_gone_is_not_completed() {
    for told_first in [true, false] {
        let mut w = inn();
        let mut spec = job("spare", 20, 0);
        spec.tied = true;
        let guest = match w.ask_on(7, USER, Request::Submit(Box::new(spec))) {
            Reply::Submitted { job, .. } => job,
            other => panic!("{other:?}"),
        };
        if told_first {
            w.submit(job("main", 20, 0));
            assert_eq!(w.ends(), [(guest, EndCause::Yield)]);
        }
        w.input(Input::Closed(ConnId(7)));
        w.report(0, guest, NodeEnd::Yielded, 0, 15);
        let got = w.state(guest);
        assert_eq!(
            got,
            (JobState::Cancelled, Reason::ClientGone),
            "{told_first}"
        );
    }
}

/// Whether the cluster queues jobs again may be changed while a run is ending.
#[test]
fn a_cancelled_guest_does_not_come_back_when_requeueing_is_switched_on() {
    let mut cfg = config(1);
    let mut spare = PartitionConfig::simple("spare", cfg.partitions[0].nodes.clone());
    spare.sharing.spare = true;
    cfg.partitions.push(spare);
    cfg.params.requeue = false;
    let mut w = World::with(cfg.clone());
    let mut lodger = job("spare", 20, 0);
    lodger.res.gres.clear();
    let guest = w.submit(lodger);
    let mut owner = job("main", 20, 0);
    owner.res.gres.clear();
    w.submit(owner);
    assert_eq!(w.ends(), [(guest, EndCause::Yield)]);
    assert_eq!(w.ask(USER, cancel(guest)), OK);
    cfg.params.requeue = true;
    w.input(Input::Configured(Box::new(cfg)));
    w.report(0, guest, NodeEnd::Yielded, 0, 15);
    assert_eq!(w.state(guest).0, JobState::Cancelled, "{:?}", w.job(guest));
}

#[test]
fn undoing_a_yielding_two_node_guest_records_attempt_preempted_and_requeues() {
    let (mut w, guest, nodes) = leaving_two_nodes();
    w.report(nodes[1], guest, NodeEnd::Yielded, 0, 15);
    assert_eq!(w.ask(USER, cancel(guest)), OK);
    assert!(matches!(
        w.ask(USER, Request::Undo(vec![JobSel::job(guest)])),
        Reply::Undone { ref back, ref failed } if back.len() == 1 && failed.is_empty()
    ));
    w.said();
    w.report(nodes[0], guest, NodeEnd::Yielded, 0, 15);
    assert_eq!(w.records(), [(guest, 0, JobState::Preempted)]);
    assert_eq!(w.job(guest).attempt, 1);
    assert_eq!(w.state(guest), (JobState::Pending, Reason::Resources));
}
