//! Reboot authority, replay and return to service, with synthetic boot identities.
use super::*;
use crate::reboot::{After, Dispatch, Order, Phase};

fn fixture() -> World {
    let mut cfg = config(1);
    cfg.params.node.reboot_program = Some("/test/reboot".into());
    cfg.params.node.resume_timeout = Some(12);
    cfg.params.return_to_service = 2;
    let mut w = World::with(cfg);
    w.hardware.boot_id = "original".into();
    w.hello(0, &[], vec![]);
    w.said();
    w
}

fn restart(asap: bool, after: After) -> Request {
    Request::Reboot(
        vec!["n0".into()],
        Some(Order {
            asap,
            force: false,
            after,
            reason: "maintenance".into(),
        }),
    )
}

fn revoke() -> Request {
    Request::Reboot(vec!["n0".into()], None)
}

fn orders(w: &mut World) -> Vec<Dispatch> {
    w.said()
        .into_iter()
        .filter_map(|e| match e {
            Effect::ToNode(NodeIdx(0), CtlMsg::Reboot(d)) => Some(*d),
            _ => None,
        })
        .collect()
}

fn result(w: &mut World, ticket: u64, check: bool, ok: bool) {
    w.input(Input::Node {
        conn: ConnId(100),
        node: NodeIdx(0),
        msg: NodeMsg::RebootResult(ticket, check, ok),
    });
}

#[test]
fn a_busy_node_waits_and_pre_dispatch_cancellation_survives_restart() {
    let mut w = fixture();
    let busy = w.submit(batch(1));
    assert_eq!(
        failed(&w.ask(USER, restart(true, After::Resume))),
        Some(ErrorCode::AccessDenied)
    );
    assert_eq!(w.ask(ROOT, restart(true, After::Resume)), OK);
    assert_eq!(w.core.node_status(NodeIdx(0)).admin, NodeAdmin::Drain);
    let next = w.submit(batch(1));
    assert_eq!(w.state(next).0, JobState::Pending);
    assert_eq!(orders(&mut w), []);
    w.restart();
    assert_eq!(w.ask(ROOT, revoke()), OK);
    assert_eq!(orders(&mut w), []);
    assert_eq!(w.state(next).0, JobState::Running);
    w.done(busy);
    w.done(next);
    assert_eq!(orders(&mut w), []);
}

#[test]
fn issued_requires_new_boot_and_current_startup_check_without_reexecution() {
    let mut w = fixture();
    let busy = w.submit(batch(1));
    assert_eq!(w.ask(ROOT, restart(false, After::Resume)), OK);
    let other = w.submit(batch(1));
    assert_eq!(w.state(other).0, JobState::Running);
    w.done(other);
    assert_eq!(orders(&mut w), []);
    w.done(busy);
    let sent = orders(&mut w);
    assert_eq!(sent.len(), 1);
    let order = &sent[0];
    assert!(!order.check);
    assert_eq!(order.boot, "original");
    assert_eq!(
        failed(&w.ask(ROOT, revoke())),
        Some(ErrorCode::NodeTransition)
    );
    w.restart();
    assert_eq!(orders(&mut w), []);
    let next = w.submit(batch(1));
    result(&mut w, order.ticket, false, true);
    result(&mut w, order.ticket, true, true);
    assert_eq!(w.state(next).0, JobState::Pending);
    w.hardware.boot_id = "new".into();
    w.hello(0, &[], vec![]);
    let check = orders(&mut w);
    assert_eq!(check.len(), 1);
    assert!(check[0].check);
    assert_eq!(check[0].boot, "new");
    result(&mut w, order.ticket + 1, true, true);
    assert_eq!(w.state(next).0, JobState::Pending);
    result(&mut w, order.ticket, true, true);
    assert_eq!(w.state(next).0, JobState::Running);
    assert!(w.core.state().reboots.is_empty());
}

#[test]
fn timeouts_failures_and_down_requests_cannot_be_auto_resumed() {
    for case in 0..4 {
        let mut w = fixture();
        let after = if case == 3 {
            After::Down
        } else {
            After::Resume
        };
        assert_eq!(w.ask(ROOT, restart(true, after)), OK);
        let order = orders(&mut w).remove(0);
        match case {
            0 => w.wait(12),
            1 => result(&mut w, order.ticket, false, false),
            _ => {
                w.hardware.boot_id = "new".into();
                w.hello(0, &[], vec![]);
                result(&mut w, order.ticket, true, case == 3);
            }
        }
        assert_eq!(w.core.state().reboots[&NodeIdx(0)].phase, Phase::Blocked);
        w.restart();
        assert_eq!(w.core.node_status(NodeIdx(0)).admin, NodeAdmin::Down);
        assert_eq!(
            w.ask(
                ROOT,
                Request::UpdateNode {
                    nodes: vec!["n0".into()],
                    state: Some(NodeTarget::Resume),
                    reason: None
                }
            ),
            OK
        );
        assert_eq!(w.core.node_status(NodeIdx(0)).admin, NodeAdmin::Up);
    }
}

#[test]
fn startup_success_cannot_override_a_new_equipment_failure() {
    let mut w = fixture();
    assert_eq!(w.ask(ROOT, restart(true, After::Resume)), OK);
    let ticket = orders(&mut w).remove(0).ticket;
    w.hardware.boot_id = "new".into();
    w.hello(0, &[], vec![]);
    assert!(orders(&mut w).remove(0).check);
    w.input(Input::Node {
        conn: ConnId(100),
        node: NodeIdx(0),
        msg: NodeMsg::Unfit("unverified device".into()),
    });
    result(&mut w, ticket, true, true);
    w.restart();
    assert_eq!(w.core.state().reboots[&NodeIdx(0)].phase, Phase::Blocked);
    assert_eq!(w.core.node_status(NodeIdx(0)).admin, NodeAdmin::Drain);
    let job = w.submit(batch(1));
    assert_eq!(w.state(job).0, JobState::Pending);
}

#[test]
fn invalid_lists_are_atomic_and_force_waits_for_process_cleanup() {
    let mut w = fixture();
    let busy = w.submit(batch(1));
    let Request::Reboot(_, Some(mut order)) = restart(true, After::Resume) else {
        unreachable!()
    };
    order.force = true;
    let invalid = Request::Reboot(vec!["n0".into(), "bogus".into()], Some(order.clone()));
    assert_eq!(
        failed(&w.ask(ROOT, invalid)),
        Some(ErrorCode::InvalidNodeName)
    );
    assert!(w.core.state().reboots.is_empty());
    assert!(w.job(busy).ending.is_none());
    assert_eq!(
        w.ask(ROOT, Request::Reboot(vec!["n0".into()], Some(order))),
        OK
    );
    assert!(w.job(busy).ending.is_some());
    assert_eq!(orders(&mut w), []);
    w.done(busy);
    assert_eq!(orders(&mut w).len(), 1);
    assert_eq!(w.state(busy).0, JobState::Pending);
}
