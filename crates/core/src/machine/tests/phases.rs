//! Phase observations never change which job runs or which attempt owns a report.

use super::*;
use crate::trace::{INVENTORIES, Interval, Kind, PER_ATTEMPT, PER_NODE, Toolkits, Trace};

fn sample(kind: Kind) -> Interval {
    Interval {
        kind,
        rank: Some(7),
        step: None,
        at: Time(19),
        us: 45,
        ok: true,
    }
}

fn reported(run: Run) -> Input {
    Input::Node {
        node: NodeIdx(0),
        conn: ConnId(100),
        msg: NodeMsg::Report(Box::new(Report {
            run,
            end: NodeEnd::Ended,
            trace: Some(Box::new(Trace {
                intervals: vec![sample(Kind::Submit), sample(Kind::Step)],
                ..Trace::default()
            })),
            ..Report::default()
        })),
    }
}

#[test]
fn scoped_placements_keep_the_selected_profile_through_replacement_and_restart() {
    use crate::msg::FoundGpu;
    let mut cfg = config(1);
    cfg.gres_types = vec!["gpu".into()];
    cfg.nodes[0].devices = vec![DeviceConfig {
        kind: "gpu".into(),
        model: None,
        file: Some("/dev/nvidia1".into()),
        units: 1,
        shared_as: None,
    }];
    let mut w = World::with(cfg);
    w.hardware.gpus = vec![
        FoundGpu {
            file: "/dev/nvidia0".into(),
            model: "other".into(),
            ..FoundGpu::default()
        },
        FoundGpu {
            file: "/dev/nvidia1".into(),
            model: "selected".into(),
            mem_mb: 8192,
            ..FoundGpu::default()
        },
    ];
    w.hardware
        .device_drivers
        .insert("/dev/nvidia1".into(), "123.4".into());
    w.hello(0, &[], vec![]);
    let mut spec = batch(1);
    spec.labels
        .push((crate::spec::BUNDLE_LABEL.into(), "1".into()));
    spec.res.gres = vec![GresReq {
        kind: "gpu".into(),
        model: None,
        count: 1,
        per: Per::Node,
    }];
    let id = w.submit(spec);
    let run = w.job(id).run();
    let before = w.job(id).trace.as_ref().unwrap().devices.clone();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].model, "selected");
    assert_eq!(before[0].driver, "123.4");
    w.hardware.gpus[1].model = "replacement".into();
    w.restart();
    w.input(reported(run));
    let recorded = w.job(id).trace.as_ref().unwrap();
    assert_eq!(recorded.devices, before);
    assert_eq!(recorded.intervals, []);
}

#[test]
fn disabled_or_late_measurements_have_no_effect() {
    let mut w = World::new();
    let id = w.submit(batch(1));
    let run = w.job(id).run();
    w.core.measure(run, Kind::Submit, Time(3), 7, true);
    w.input(reported(run));
    assert!(w.job(id).trace.is_none());
    assert_eq!(w.job(id).state, JobState::Completed);
    assert!(!w.log.iter().any(|e| matches!(e, Event::Phase { .. })));
}

#[test]
fn timed_schedule_is_replayable_and_requeue_isolates_attempts() {
    let mut cfg = config(1);
    cfg.params.node.trace_phases = true;
    let mut w = World::with(cfg);
    let id = w.submit(JobSpec {
        hold: true,
        ..batch(32)
    });
    let run = w.job(id).run();
    w.core.measure(run, Kind::Submit, Time(0), 23, true);
    w.core.handle(
        Time(34),
        Input::Request {
            conn: ConnId(1),
            caller: cred(USER).into(),
            request: Request::Release(sel(id)),
        },
    );
    w.now = 34;
    let mut time = 0;
    w.core.settle_measured(Time(w.now), || {
        time += 714;
        time
    });
    w.flush();
    let trace = w.job(id).trace.as_ref().unwrap();
    assert_eq!(trace.intervals.len(), 2);
    let schedule = trace.intervals[1];
    assert_eq!(
        (schedule.kind, schedule.us, schedule.at),
        (Kind::Schedule, 714, Time(34))
    );
    assert_eq!(
        w.ask(
            USER,
            Request::Requeue {
                jobs: sel(id),
                hold: true,
                incomplete: false
            }
        ),
        OK
    );
    w.input(reported(run));
    let archived = w
        .effects
        .iter()
        .find_map(|e| match e {
            Effect::History(j) if j.run() == run => j.trace.as_deref(),
            _ => None,
        })
        .unwrap();
    assert_eq!(archived.intervals.len(), 3);
    assert_eq!(
        archived.intervals[2],
        Interval {
            rank: Some(0),
            ..sample(Kind::Step)
        }
    );
    assert_eq!(archived.omitted, 1);
    assert_ne!(w.job(id).run(), run);
    w.core
        .measure(run, Kind::ControllerProlog, Time(w.now), 89, true);
    w.input(reported(run));
    assert!(w.job(id).trace.is_none());
    assert_eq!(w.job(id).state, JobState::Pending);
}

#[test]
fn bounded_reports_keep_only_valid_intervals_and_the_leads_script() {
    let mut trace = Trace::default();
    let mut report = Trace {
        intervals: vec![sample(Kind::Step); PER_NODE + 7],
        script_sha256: Some([9; 32]),
        tools: BTreeMap::from([(0, Toolkits::default()), (1, Toolkits::default())]),
        ..Trace::default()
    };
    report.intervals[0] = sample(Kind::ControllerProlog);
    report.intervals[1].at = Time(-1);
    report.bound_node();
    assert_eq!(report.intervals.len(), PER_NODE);
    assert_eq!(report.omitted, 7);
    assert_eq!(report.tools.len(), 1);
    trace.receive(1, &report);
    assert_eq!(trace.script_sha256, None);
    trace.receive(0, &report);
    assert_eq!(trace.script_sha256, Some([9; 32]));
    for rank in 2..=INVENTORIES {
        trace.receive(rank as u32, &report);
    }
    assert_eq!(trace.intervals.len(), PER_ATTEMPT);
    assert_eq!(trace.tools.len(), INVENTORIES);
    assert_eq!(
        trace.omitted as usize,
        (INVENTORIES + 1) * (PER_NODE + 7) - PER_ATTEMPT + 1
    );
    trace.omitted = u32::MAX;
    trace.record(sample(Kind::Epilog), usize::MAX);
    assert_eq!(trace.omitted, u32::MAX);
    assert_eq!(trace.intervals.len(), PER_ATTEMPT);
}
