//! Real private daemons, loopback carrier and an isolated temperature file.
//! No GPU hardware, production state or real temperature sensor is used.

use purr_core::cluster::{ClusterConfig, NodeAdmin, NodeConfig};
use purr_core::ids::{ConnId, NodeIdx};
use purr_core::job::{EndCause, Exit, NodeEnd};
use purr_core::machine::{Core, Effect, Input};
use purr_core::msg::{CtlMsg, NodeMsg};
use purr_core::soak::{Fault, Policy, Probe, Stage, Trigger, expected};
use purr_core::spec::JobKind;
use purr_core::state::State;
use purr_core::time::Span;

use crate::fixture::{Client, Ctl, Job, Node, Setup, now, request, step};

tests!(
    two_private_daemons_complete_the_controller_ladder,
    withdrawing_one_ticket_stops_the_worker_but_keeps_periodic_health,
    failure_of_a_step_triggers_a_check_while_the_job_is_still_live,
    an_overheated_node_never_starts_the_script,
    a_broken_broadcast_and_an_unreadable_sensor_are_faults,
    periodic_sample_on_an_active_allocation_reports_a_broken_fabric,
);

fn setup(ctl: &Ctl) -> Setup {
    let sensor = ctl.path("millidegrees");
    std::fs::write(&sensor, "45000\n").unwrap();
    let mut setup = Setup::default();
    setup.params.soak = Some(Box::new(Policy {
        sensor: sensor.display().to_string(),
        fabric: "lo".into(),
        memory_mib: 1,
        heat: Span::from_secs(1),
        ..Policy::default()
    }));
    setup
}

fn two_private_daemons_complete_the_controller_ladder() {
    let ctl = Ctl::new();
    let mut nodes = [ctl.node("soak-a"), ctl.node("soak-b")];
    let mut cfg = ClusterConfig::default();
    cfg.params.node = setup(&ctl).params;
    cfg.params.node.soak.as_mut().unwrap().peers = 2;
    cfg.nodes = nodes
        .iter()
        .map(|n| NodeConfig::simple(&n.name, 1, 1, 1))
        .collect();
    let mut core = Core::new(cfg, State::default(), now());
    for (i, n) in nodes.iter().enumerate() {
        core.handle(
            now(),
            Input::Hello {
                conn: ConnId(i as u64 + 1),
                hello: Box::new(n.hello.clone()),
            },
        );
        core.settle(now());
    }
    for want in [
        Stage::Memory,
        Stage::Reduce,
        Stage::Broadcast(expected(2)),
        Stage::Thermal,
    ] {
        let output = core.take();
        assert!(output.fatal.is_none());
        let mut count = 0;
        for effect in output.effects {
            if let Effect::ToNode(node, msg) = effect {
                if let CtlMsg::Probe(order) = msg {
                    assert_eq!(order.stage, want);
                    assert_eq!(usize::from(order.rank), node.idx());
                    count += 1;
                }
                nodes[node.idx()].send(&msg);
            }
        }
        assert_eq!(count, 2);
        for (i, n) in nodes.iter_mut().enumerate() {
            assert_eq!(core.node_status(NodeIdx(i as u32)).admin, NodeAdmin::Soak);
            loop {
                let msg = n.next();
                let done = matches!(msg, NodeMsg::Probe(_));
                if let NodeMsg::Probe(reply) = &msg {
                    assert!(reply.result.is_ok(), "{reply:?}");
                }
                core.handle(
                    now(),
                    Input::Node {
                        node: NodeIdx(i as u32),
                        conn: ConnId(i as u64 + 1),
                        msg,
                    },
                );
                core.settle(now());
                if done {
                    break;
                }
            }
        }
    }
    assert!(
        core.state()
            .nodes
            .iter()
            .all(|n| n.status.admin == NodeAdmin::Up)
    );
}

fn registration(node: &mut Node) {
    let msg = node.next();
    assert!(
        matches!(msg, NodeMsg::Health(Trigger::Registration, Ok(s))
        if s.carrier && s.milli_c == 45_000 && s.free_mib > 0),
        "{msg:?}"
    );
}

fn withdrawing_one_ticket_stops_the_worker_but_keeps_periodic_health() {
    let ctl = Ctl::new();
    let mut s = setup(&ctl);
    s.params.soak.as_mut().unwrap().interval = Span::from_secs(1);
    let mut node = ctl.start("n", s);
    registration(&mut node);
    let order = |ticket, stage| {
        CtlMsg::Probe(Probe {
            ticket,
            stage,
            rank: 0,
        })
    };
    node.send(&order(31, Stage::Thermal));
    node.send(&CtlMsg::AbortProbe(31));
    node.send(&order(32, Stage::Memory));
    node.send(&CtlMsg::AbortProbe(31));
    assert!(
        matches!(node.next(), NodeMsg::Probe(reply) if reply.ticket == 32 && reply.result.is_ok())
    );
    assert!(matches!(
        node.next(),
        NodeMsg::Health(Trigger::Periodic, Ok(_))
    ));
}

fn failure_of_a_step_triggers_a_check_while_the_job_is_still_live() {
    let ctl = Ctl::new();
    let mut node = ctl.start("n", setup(&ctl));
    registration(&mut node);
    let job = Job::new(&node, JobKind::Alloc);
    let run = job.launch(&mut node);
    assert!(matches!(node.next(), NodeMsg::Health(Trigger::Launch(r), Ok(_)) if r == run));
    let step = request(&job, step("exit 19", &job.work()));
    let outcome = Client::knock(&node, &step, &[]).finish();
    assert_eq!(outcome.ended.unwrap().0.code, 19);
    assert!(matches!(node.next(), NodeMsg::Health(Trigger::Failure(r), Ok(_)) if r == run));
    node.send(&CtlMsg::End {
        run,
        cause: EndCause::Released(Exit::default()),
    });
    node.report(run);
}

fn an_overheated_node_never_starts_the_script() {
    let ctl = Ctl::new();
    let mut node = ctl.start("n", setup(&ctl));
    registration(&mut node);
    std::fs::write(ctl.path("millidegrees"), "85000").unwrap();
    let job = Job::batch(&node, "#!/bin/sh\ntouch should-not-exist\n");
    let run = job.launch(&mut node);
    assert!(
        matches!(node.next(), NodeMsg::Health(Trigger::Launch(r), Err(Fault::Hot(85_000))) if r == run)
    );
    assert_eq!(node.report(run).end, NodeEnd::BadNode);
    assert!(!job.work().join("should-not-exist").exists());
}

fn a_broken_broadcast_and_an_unreadable_sensor_are_faults() {
    let ctl = Ctl::new();
    let mut node = ctl.start("n", setup(&ctl));
    registration(&mut node);
    let dispatch = |node: &mut Node, ticket, stage| {
        node.send(&CtlMsg::Probe(Probe {
            ticket,
            stage,
            rank: 0,
        }));
        let NodeMsg::Probe(result) = node.next() else {
            panic!("missing probe reply")
        };
        assert_eq!(result.ticket, ticket);
        result.result.unwrap_err()
    };
    assert_eq!(
        dispatch(&mut node, 2, Stage::Broadcast([0; 16])),
        Fault::Collective
    );
    std::fs::write(ctl.path("millidegrees"), "sensor disconnected").unwrap();
    assert_eq!(dispatch(&mut node, 3, Stage::Memory), Fault::Sensor);
}

fn periodic_sample_on_an_active_allocation_reports_a_broken_fabric() {
    let ctl = Ctl::new();
    let mut s = setup(&ctl);
    s.params.soak.as_mut().unwrap().interval = Span::from_secs(1);
    let mut node = ctl.start("n", s);
    registration(&mut node);
    let job = Job::new(&node, JobKind::Alloc);
    let run = job.launch(&mut node);
    assert!(matches!(
        node.next(),
        NodeMsg::Health(Trigger::Launch(_), Ok(_))
    ));
    assert!(matches!(
        node.next(),
        NodeMsg::Health(Trigger::Periodic, Ok(_))
    ));
    let mut params = node.setup.params.clone();
    params.soak.as_mut().unwrap().fabric = "no-link-purr".into();
    node.send(&CtlMsg::Welcome {
        node: NodeIdx(0),
        cluster: "test".into(),
        params: Box::new(params),
    });
    assert!(matches!(
        node.next(),
        NodeMsg::Health(Trigger::Registration, Err(Fault::Fabric))
    ));
    assert!(matches!(
        node.next(),
        NodeMsg::Health(Trigger::Periodic, Err(Fault::Fabric))
    ));
    node.send(&CtlMsg::End {
        run,
        cause: EndCause::Released(Exit::default()),
    });
    node.report(run);
}
