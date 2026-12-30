use super::*;
use crate::ids::JobId;
use crate::spec::Constraint;

#[test]
fn a_plain_knock_cannot_smuggle_an_exact_runtime_request() {
    let slot = RankSlot {
        run: Run {
            job: JobId(77),
            attempt: 2,
        },
        node: 1,
        step: StepId::Num(3),
        serial: 15,
        started: crate::time::Time(99),
        rank: 0,
        pid: 25,
    };
    let extra = Extras {
        debug_pin: Some([2; 32]),
        rank_slot: Some(slot),
        ..Extras::default()
    };
    let ordinary = postcard::to_stdvec(&Extras::default()).unwrap();
    assert_eq!(postcard::to_stdvec(&extra).unwrap(), ordinary);
    assert_eq!(
        postcard::from_bytes::<Extras>(&ordinary).unwrap(),
        Extras::default()
    );
    let ask = Box::new(StepRequest {
        job: slot.run.job,
        spec: StepSpec::default(),
        immediate: true,
    });
    let legacy = Knock::RankShell(ask.clone(), Box::default(), slot);
    let exact = Knock::DebugRank(ask, Box::default(), slot, [2; 32]);
    let bytes = postcard::to_stdvec(&exact).unwrap();
    assert_ne!(bytes[0], postcard::to_stdvec(&legacy).unwrap()[0]);
    assert_eq!(postcard::from_bytes::<Knock>(&bytes).unwrap(), exact);
    assert!(postcard::from_bytes::<Knock>(&bytes[..bytes.len() - 1]).is_err());
}

#[test]
fn old_step_replies_keep_the_original_usage_bytes_and_new_queries_include_counters() {
    use crate::job::{Energy, Measurements, Step, StepId};
    use crate::time::Time;
    let over = Step {
        id: StepId::Batch,
        name: "a".into(),
        start: Time(1),
        end: Time(2),
        exit: Exit::default(),
        state: crate::job::JobState::Completed,
        tasks: 1,
        cpus: 2,
        nodes: 1,
        usage: crate::job::Usage::default(),
    };
    let mut response = Box::new(NodeUsage {
        steps: Vec::new(),
        over: vec![over],
    });
    let old = [
        10, 0, 1, 0, 1, b'a', 2, 4, 0, 0, 3, 1, 2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    ];
    let legacy = FromStep::StepUsage(response.clone());
    assert_eq!(postcard::from_bytes::<FromStep>(&old).unwrap(), legacy);
    response.over[0].usage.measurements = Some(Measurements {
        energy: Some(Energy {
            mj: 2025,
            observed_us: 4000,
        }),
        ..Measurements::default()
    });
    assert_eq!(
        postcard::to_stdvec(&FromStep::StepUsage(response.clone())).unwrap(),
        old
    );
    let detailed = FromStep::MeasuredSteps(response);
    let bytes = postcard::to_stdvec(&detailed).unwrap();
    assert_eq!(postcard::from_bytes::<FromStep>(&bytes).unwrap(), detailed);
}

// Produced by the 0.1.0 client protocol for step 9 on two nodes. The bytes after each
// nested record matter: reading one extra field there shifts the rest of the layout.
const GRANT_V1: &[u8] = &[
    1, 42, 0, 1, 99, 4, 109, 97, 105, 110, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 4, 128, 32, 2, 0, 0, 1, 0, 2,
    128, 32, 1, 0, 0, 0, 0, 2, 0, 2, 110, 49, 0, 0, 0, 1, 2, 110, 50, 0, 0, 0, 0, 0, 128, 137, 122,
    128, 211, 14, 0, 0, 0, 0, 0, 0, 9, 2, 0, 0, 2, 4, 1, 2, 1, 2,
];

#[test]
fn a_grant_crosses_an_upgrade_in_either_direction() {
    let mut grant = postcard::from_bytes::<FromStep>(GRANT_V1).unwrap();
    let FromStep::Granted { info, step, layout } = &mut grant else {
        panic!("expected a grant");
    };
    assert_eq!(info.run.job, JobId(42));
    assert_eq!((*step, layout[1].first_task), (9, 2));
    assert_eq!(info.peers[1].name, "n2");
    assert_eq!(info.alloc.nodes[1].mem_mb, 4096);
    assert_eq!(
        (info.spec.assoc, info.alloc.assoc, info.alloc.billing),
        (0, 0, 0)
    );
    assert!(info.spec.qos.is_none());
    assert_eq!(info.spec.deadline, None);
    assert!(info.spec.res.extras.is_none());
    assert_eq!(info.alloc.licenses, []);
    assert_eq!(info.peers[1].network, (String::new(), String::new()));

    let run = Arc::make_mut(info);
    let spec = Arc::make_mut(&mut run.spec);
    spec.assoc = 13;
    spec.qos = Some("short".into());
    spec.deadline = Some(crate::time::Time::from_secs(12345));
    spec.res.constraint = Some(Constraint::All(vec![
        Constraint::Count(Box::new(Constraint::Has("fast".into())), 2),
        Constraint::OneOf(vec![Constraint::Has("gpu".into())]),
    ]));
    spec.res
        .set_extras(|e| e.licenses = Some("solver:2".into()));
    spec.res
        .set_extras(|e| e.specialization = Some(crate::specialization::Request::Threads(1)));
    run.peers[1].network = ("root.leaf.".into(), "switch.switch.".into());
    let alloc = Arc::make_mut(&mut run.alloc);
    alloc.assoc = 14;
    alloc.nodes[0].application = Some(crate::bits::BitSet::first(3));
    alloc.billing = 2048;
    alloc.licenses = vec![("solver".into(), 2)];
    let full = info.clone();

    // These fields never belonged to the direct step protocol.
    assert_eq!(postcard::to_stdvec(&grant).unwrap(), GRANT_V1);
    // The following ordinary message must keep all the additional fields.
    let bytes = postcard::to_stdvec(&full).unwrap();
    assert_eq!(postcard::from_bytes::<RunInfo>(&bytes).unwrap(), *full);
}

#[test]
fn step_protocol_x11_mux_frames_and_lz4_preserve_v1_wire_compatibility() {
    let x11 = X11StepSpec {
        target: X11Target::First,
        screen: 0,
        proxy_cookie: [0x5a; 16],
    };
    let with_local_x11 = Extras {
        x11: Some(x11),
        ..Extras::default()
    };
    // Local-only `Extras.x11` is skipped so plain `StepWith`/`JoinWith` bytes never drift.
    assert_eq!(
        postcard::to_stdvec(&with_local_x11).unwrap(),
        postcard::to_stdvec(&Extras::default()).unwrap()
    );
    assert!(X11Target::First.matches_node(0, 4));
    assert!(!X11Target::First.matches_node(1, 4));
    assert!(X11Target::Last.matches_node(3, 4));
    assert!(!X11Target::Last.matches_node(2, 4));
    assert!(X11Target::All.matches_node(2, 4));
    assert!(X11Target::Batch.matches_node(0, 4));

    let run = Run {
        job: JobId(91),
        attempt: 1,
    };
    let attach = Knock::X11Attach(run, Box::default(), x11);
    let attach_bytes = postcard::to_stdvec(&attach).unwrap();
    assert_eq!(
        postcard::from_bytes::<Knock>(&attach_bytes).unwrap(),
        attach
    );

    let step_knock = Knock::X11Step(
        Box::new(StepRequest {
            job: run.job,
            spec: StepSpec::default(),
            immediate: false,
        }),
        Box::default(),
        x11,
    );
    let step_bytes = postcard::to_stdvec(&step_knock).unwrap();
    assert_eq!(
        postcard::from_bytes::<Knock>(&step_bytes).unwrap(),
        step_knock
    );

    let join_knock = Knock::X11Join(
        Box::new(StepPart {
            run,
            step: 2,
            spec: StepSpec::default(),
            layout: vec![StepNode {
                rank: 1,
                first_task: 1,
                tasks: 1,
                cpus: 1,
            }],
        }),
        Box::default(),
        x11,
    );
    let join_bytes = postcard::to_stdvec(&join_knock).unwrap();
    assert_eq!(
        postcard::from_bytes::<Knock>(&join_bytes).unwrap(),
        join_knock
    );

    for frame in [
        ToStep::X11Data {
            channel: 7,
            data: vec![0x6c, 0x00, 0x0b, 0x00],
        },
        ToStep::X11Close { channel: 7 },
        ToStep::StdinLz4 {
            raw_len: 4096,
            data: vec![0x1f, 0x01, 0x00],
        },
    ] {
        let encoded = postcard::to_stdvec(&frame).unwrap();
        assert_eq!(postcard::from_bytes::<ToStep>(&encoded).unwrap(), frame);
    }

    for frame in [
        FromStep::X11Open { channel: 7 },
        FromStep::X11Data {
            channel: 7,
            data: vec![0x01, 0x00, 0x0b, 0x00],
        },
        FromStep::X11Close { channel: 7 },
    ] {
        let encoded = postcard::to_stdvec(&frame).unwrap();
        assert_eq!(postcard::from_bytes::<FromStep>(&encoded).unwrap(), frame);
    }

    // Existing v1 grant bytes remain bit-identical.
    let grant = postcard::from_bytes::<FromStep>(GRANT_V1).unwrap();
    assert_eq!(postcard::to_stdvec(&grant).unwrap(), GRANT_V1);
}
