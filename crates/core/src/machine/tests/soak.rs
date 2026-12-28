//! Qualification, reconnection and live health assessments.

use super::*;
use crate::soak::{
    Evidence, Fault, Policy, Probe, Reply as ProbeReply, Sample, Stage, Trigger, contribution,
    expected,
};

fn policy(peers: u16, rounds: u16) -> ClusterConfig {
    let mut cfg = config(u32::from(peers));
    cfg.params.node.soak = Some(Box::new(Policy {
        peers,
        rounds,
        memory_mib: 1,
        heat: Span::from_secs(1),
        sensor: "/cpu/temp".into(),
        fabric: "lo".into(),
        ..Policy::default()
    }));
    cfg.params.return_to_service = 2;
    cfg
}

fn world(peers: u16, rounds: u16) -> World {
    World::with(config(u32::from(peers))).reconfigure(policy(peers, rounds), false)
}

fn orders(w: &mut World) -> Vec<(NodeIdx, Probe)> {
    w.said()
        .into_iter()
        .filter_map(|e| match e {
            Effect::ToNode(n, CtlMsg::Probe(p)) => Some((n, p)),
            _ => None,
        })
        .collect()
}

fn change(target: NodeTarget) -> Request {
    Request::UpdateNode {
        nodes: vec!["n0".into()],
        state: Some(target),
        reason: Some("inspection".into()),
    }
}

fn sample() -> Sample {
    Sample {
        milli_c: 45_000,
        free_mib: 512,
        carrier: true,
    }
}

fn packet(p: Probe) -> NodeMsg {
    let evidence = match p.stage {
        Stage::Memory => Evidence::Memory(1),
        Stage::Reduce => Evidence::Reduced(contribution(p.rank)),
        Stage::Broadcast(_) => Evidence::Verified,
        Stage::Thermal => Evidence::Thermal(60_000, Span::from_secs(1)),
    };
    NodeMsg::Probe(ProbeReply {
        ticket: p.ticket,
        result: Ok((sample(), evidence)),
    })
}

fn send(w: &mut World, node: NodeIdx, msg: NodeMsg) {
    let conn = w.core.link(node).unwrap().conn.unwrap();
    w.input(Input::Node { conn, node, msg });
}

fn advance(w: &mut World, peers: u16, stage: Stage) {
    let messages = orders(w);
    assert_eq!(messages.len(), usize::from(peers));
    if stage == Stage::Thermal {
        w.wait(1);
    }
    for (node, p) in messages.into_iter().rev() {
        assert_eq!(p.stage, stage);
        assert_eq!(w.core.node_status(node).admin, NodeAdmin::Soak);
        send(w, node, packet(p));
        // Repetition must not count for a missing member or a later stage.
        send(w, node, packet(p));
    }
}

fn qualify(w: &mut World, peers: u16) {
    for stage in [
        Stage::Memory,
        Stage::Reduce,
        Stage::Broadcast(expected(peers)),
        Stage::Thermal,
    ] {
        advance(w, peers, stage);
    }
}

#[test]
fn only_a_complete_collective_in_every_round_returns_a_cohort_to_service() {
    let mut w = world(2, 2);
    let waiting = w.submit(batch(1));
    let unavailable = (JobState::Pending, Reason::ReqNodeNotAvail);
    assert_eq!(w.state(waiting), unavailable);
    qualify(&mut w, 2);
    assert_eq!(w.state(waiting), unavailable);
    qualify(&mut w, 2);
    assert_eq!(w.state(waiting).0, JobState::Running);
    assert_eq!(w.core.node_status(NodeIdx(1)).admin, NodeAdmin::Up);
    assert_eq!(w.admin(), NodeAdmin::Up);
}

#[test]
fn a_restart_or_a_replacement_link_never_reuses_an_old_pass() {
    let mut w = world(1, 1);
    for stage in [Stage::Memory, Stage::Reduce, Stage::Broadcast(expected(1))] {
        advance(&mut w, 1, stage);
    }
    let (n, old) = orders(&mut w)[0];
    w.wait(1);
    let bytes = postcard::to_stdvec(w.core.state()).unwrap();
    w.core.st = postcard::from_bytes(&bytes).unwrap();
    w.restart();
    assert_eq!(w.admin(), NodeAdmin::Soak);
    send(&mut w, n, packet(old));
    let (_, fresh) = orders(&mut w)[0];
    assert_eq!(fresh.stage, Stage::Memory);
    assert!(fresh.ticket > old.ticket);
    w.hello_as(0, &[], vec![], [1; 16], 201);
    w.input(Input::Node {
        conn: ConnId(100),
        node: n,
        msg: packet(fresh),
    });
    send(&mut w, n, packet(fresh));
    qualify(&mut w, 1);
    assert_eq!(w.admin(), NodeAdmin::Up);
}

#[test]
fn quarantine_survives_recovery_return_to_service_and_administrative_shortcuts() {
    let mut w = world(1, 1);
    let (node, p) = orders(&mut w)[0];
    send(
        &mut w,
        node,
        NodeMsg::Probe(ProbeReply {
            ticket: p.ticket,
            result: Err(Fault::Memory),
        }),
    );
    assert_eq!(w.admin(), NodeAdmin::Quarantine);
    w.restart();
    w.lose(0);
    w.wait(301);
    w.hello(0, &[], vec![]);
    assert_eq!(w.admin(), NodeAdmin::Quarantine);
    assert_eq!(orders(&mut w), []);
    for target in [NodeTarget::Drain, NodeTarget::Down] {
        assert_eq!(w.ask(ROOT, change(target)), OK);
        assert_eq!(w.admin(), NodeAdmin::Quarantine);
        assert_eq!(
            failed(&w.ask(ROOT, change(NodeTarget::Resume))),
            Some(ErrorCode::NodeTransition)
        );
    }
    assert_eq!(
        failed(&w.ask(USER, change(NodeTarget::Soak))),
        Some(ErrorCode::AccessDenied)
    );
    assert_eq!(w.ask(ROOT, change(NodeTarget::Soak)), OK);
    assert_eq!(
        failed(&w.ask(ROOT, change(NodeTarget::Resume))),
        Some(ErrorCode::NodeTransition)
    );
    qualify(&mut w, 1);
    assert_eq!(w.admin(), NodeAdmin::Up);
}

#[test]
fn invalid_reductions_and_short_thermal_runs_fail_closed() {
    let mut w = world(2, 1);
    advance(&mut w, 2, Stage::Memory);
    let (node, p) = orders(&mut w)[0];
    send(
        &mut w,
        node,
        NodeMsg::Probe(ProbeReply {
            ticket: p.ticket,
            result: Ok((sample(), Evidence::Reduced([0; 16]))),
        }),
    );
    assert!(
        w.core
            .state()
            .nodes
            .iter()
            .all(|n| n.status.admin == NodeAdmin::Quarantine)
    );
    let mut w = world(1, 1);
    for s in [Stage::Memory, Stage::Reduce, Stage::Broadcast(expected(1))] {
        advance(&mut w, 1, s);
    }
    let (n, p) = orders(&mut w)[0];
    // The daemon claims one second of work before any time passed.
    send(&mut w, n, packet(p));
    assert_eq!(w.admin(), NodeAdmin::Quarantine);
}

#[test]
fn timeout_and_late_success_cannot_promote_or_reset_the_latch() {
    let mut w = world(1, 1);
    let (n, p) = orders(&mut w)[0];
    w.now += 30_000;
    send(&mut w, n, packet(p));
    assert_eq!(w.admin(), NodeAdmin::Quarantine);
    let mut w = world(1, 1);
    w.wait(30);
    assert_eq!(w.admin(), NodeAdmin::Quarantine);
    let mut w = world(1, 1);
    qualify(&mut w, 1);
    w.wait(59);
    assert_eq!(w.admin(), NodeAdmin::Quarantine);
    send(&mut w, n, NodeMsg::Health(Trigger::Periodic, Ok(sample())));
    assert_eq!(w.admin(), NodeAdmin::Quarantine);
}

#[test]
fn live_failure_blocks_new_work_and_repair_waits_for_running_work_to_finish() {
    let mut w = world(1, 1);
    qualify(&mut w, 1);
    let job = w.submit(batch(1));
    let hot = Sample {
        milli_c: 85_000,
        ..sample()
    };
    send(
        &mut w,
        NodeIdx(0),
        NodeMsg::Health(Trigger::Periodic, Ok(hot)),
    );
    let waiting = w.submit(batch(1));
    assert_eq!(w.state(job).0, JobState::Running);
    assert_eq!(w.state(waiting).0, JobState::Pending);
    assert_eq!(w.admin(), NodeAdmin::Quarantine);
    assert_eq!(w.ask(ROOT, change(NodeTarget::Soak)), OK);
    assert_eq!(orders(&mut w), []);
    w.done(job);
    qualify(&mut w, 1);
    assert_eq!(w.state(waiting).0, JobState::Running);
}

#[test]
fn a_removed_policy_does_not_release_an_incomplete_ladder() {
    let mut w = world(1, 1);
    let (n, p) = orders(&mut w)[0];
    let mut w = w.reconfigure(config(1), false);
    send(&mut w, n, packet(p));
    w.restart();
    assert_eq!(w.admin(), NodeAdmin::Soak);
    assert_eq!(orders(&mut w), []);
    assert_eq!(
        failed(&w.ask(ROOT, change(NodeTarget::Resume))),
        Some(ErrorCode::NodeTransition)
    );
    assert_eq!(
        failed(&w.ask(ROOT, change(NodeTarget::Soak))),
        Some(ErrorCode::NodeTransition)
    );
    let mut w = w.reconfigure(policy(1, 1), false);
    qualify(&mut w, 1);
    assert_eq!(w.admin(), NodeAdmin::Up);
}
