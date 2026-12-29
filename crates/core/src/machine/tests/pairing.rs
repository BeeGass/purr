//! The real controller and scheduler, with scripted process measurements.

use super::*;
use crate::pairing::{Load, Observation};

fn site(nodes: u32, cards: usize, enabled: bool) -> World {
    let mut cfg = config(nodes);
    cfg.gres_types = vec!["gpu".into(), "shard".into()];
    cfg.params.node.gpu_pairing = enabled;
    cfg.partitions[0].gpu_pairing = enabled;
    for node in &mut cfg.nodes {
        node.devices = vec![
            DeviceConfig {
                kind: "gpu".into(),
                model: None,
                file: None,
                units: 10,
                shared_as: Some("shard".into()),
            };
            cards
        ];
    }
    World::with(cfg)
}

fn task(name: &str, shards: u32) -> JobSpec {
    let mut spec = batch(1);
    spec.name = name.into();
    spec.res.gres.push(GresReq {
        kind: "shard".into(),
        model: None,
        count: shards,
        per: Per::Node,
    });
    spec
}

fn location(w: &World, job: JobId) -> (NodeIdx, u16) {
    let alloc = &w.job(job).alloc.as_ref().unwrap().nodes[0];
    (alloc.node, alloc.devices[0].device)
}

fn reading(w: &World, job: JobId, load: Load) -> Observation {
    Observation {
        run: w.job(job).run(),
        device: location(w, job).1,
        load,
    }
}

fn report(w: &mut World, node: u32, readings: Vec<Observation>) {
    w.input(Input::Node {
        conn: ConnId(100 + u64::from(node)),
        node: NodeIdx(node),
        msg: NodeMsg::GpuProfiles(readings),
    });
}

fn train(w: &mut World, name: &str, load: Load) {
    let task = w.submit(task(name, 4));
    let datum = reading(w, task, load);
    report(w, 0, vec![datum]);
    w.wait(1);
    report(w, 0, vec![datum]);
    w.done(task);
}

#[test]
fn slow_clocks_require_live_busy_samples_on_the_held_device() {
    use crate::msg::{GpuMem, GpuReport, GpuState, GpuUse};
    let mut w = site(1, 1, true);
    let mut cfg = w.core.config().clone();
    cfg.params.node.slow.clock_mhz = 400;
    w.input(Input::Configured(Box::new(cfg)));
    let id = w.submit(task("check", 5));
    let run = w.job(id).run();
    let send = |w: &mut World, busy, clock_mhz| {
        let gpu = GpuState {
            clock_mhz,
            mem_mb: 1000,
            ..GpuState::default()
        };
        let item = GpuUse {
            run,
            busy,
            memory: vec![GpuMem {
                device: 0,
                used_mb: 50,
                peak_mb: 50,
            }],
            idle: Span(0),
            frozen: false,
        };
        w.input(Input::Node {
            conn: ConnId(100),
            node: NodeIdx(0),
            msg: NodeMsg::Gpus(Box::new(GpuReport {
                devices: vec![Some(gpu)],
                runs: vec![item],
            })),
        });
    };
    for busy in [71, 71, 1, 70, 70] {
        send(&mut w, busy, 300);
        w.wait(1);
    }
    for on in [true, false] {
        assert_eq!(w.ask(ROOT, Request::Suspend { jobs: sel(id), on }), OK);
    }
    for _ in 0..2 {
        send(&mut w, 72, 300);
        w.wait(1);
    }
    assert!(w.job(id).work.is_none());
    send(&mut w, 72, 300);
    send(&mut w, 74, 300);
    assert_eq!(w.job(id).work.as_ref().unwrap().warnings.len(), 1);
    w.restart();
    assert_eq!(w.job(id).work.as_ref().unwrap().warnings.len(), 1);
    send(&mut w, 75, 2000);
    assert!(
        !w.core
            .link(NodeIdx(0))
            .unwrap()
            .gpus
            .as_ref()
            .unwrap()
            .devices[0]
            .unwrap()
            .slowed
    );
}

fn pressure(kind: usize, peak: u8) -> Load {
    let rate = |i| if i == kind { peak } else { 100 - peak };
    Load {
        compute: rate(0),
        resident: 20,
        memory: Some(rate(1)),
        pcie: Some(rate(2)),
        nvlink: Some(rate(3)),
        tensor: Some(rate(0)),
    }
}

fn hosts(w: &mut World, a: Load, b: Load) -> [JobId; 2] {
    let owners = [w.submit(task("left", 6)), w.submit(task("right", 6))];
    let first = reading(w, owners[0], a);
    let last = reading(w, owners[1], b);
    report(w, 0, vec![first, last]);
    owners
}

#[test]
fn only_fresh_measurements_for_the_current_user_affect_feasible_shares() {
    let compute = pressure(0, 90);
    let memory = pressure(1, 90);
    for test in [
        "ordinary",
        "different user",
        "expired",
        "replaced link",
        "whole GPU",
    ] {
        let mut w = site(1, 2, true);
        train(&mut w, "compute", compute);
        w.restart();
        let owners = hosts(&mut w, compute, memory);
        match test {
            "expired" => w.wait(5),
            "replaced link" => {
                let runs = owners.map(|id| w.job(id).run());
                w.hello_as(0, &runs, Vec::new(), [1; 16], 333);
            }
            "whole GPU" => {
                let mut whole = task("compute", 1);
                whole.res.gres[0].kind = "gpu".into();
                let id = w.submit(whole);
                assert_eq!(w.state(id).0, JobState::Pending);
                continue;
            }
            _ => {}
        }
        let uid = if test == "different user" {
            OTHER
        } else {
            USER
        };
        let job = w.submit_as(uid, task("compute", 4));
        let chosen = if test == "ordinary" {
            owners[1]
        } else {
            owners[0]
        };
        assert_eq!(location(&w, job), location(&w, chosen), "{test}");
    }
}

#[test]
fn invalid_or_repeated_rows_do_not_create_a_profile() {
    let mut w = site(1, 2, true);
    let first = w.submit(task("short", 5));
    let sample = reading(&w, first, pressure(0, 85));
    let mut stale = sample;
    stale.run.attempt += 1;
    let mut invalid = sample;
    invalid.load.compute = 101;
    report(
        &mut w,
        0,
        vec![
            sample,
            sample,
            stale,
            invalid,
            Observation {
                device: 1,
                ..sample
            },
        ],
    );
    report(&mut w, 0, vec![stale, invalid]);
    w.done(first);
    assert!(!w.log.iter().any(|e| matches!(e, Event::GpuProfile { .. })));
    let mut off = site(1, 2, false);
    train(&mut off, "short", pressure(0, 85));
    assert!(
        !off.log
            .iter()
            .any(|e| matches!(e, Event::GpuProfile { .. }))
    );
}

#[test]
fn node_ranking_can_follow_measured_interconnect_load() {
    let mut w = site(2, 1, true);
    let io = pressure(2, 92);
    train(&mut w, "upload", io);
    let cpu = pressure(0, 92);
    for (node, load) in [(0, io), (1, cpu)] {
        let mut pinned = task("owner", 6);
        pinned.res.nodelist = vec![format!("n{node}")];
        let id = w.submit(pinned);
        let sample = reading(&w, id, load);
        report(&mut w, node, vec![sample]);
    }
    let job = w.submit(task("upload", 4));
    assert_eq!(location(&w, job).0, NodeIdx(1));
}

#[test]
fn failed_jobs_and_unrelated_programs_cannot_train_the_request() {
    let mut w = site(1, 2, true);
    let compute = pressure(0, 90);
    let failed = w.submit(task("work", 4));
    let sample = reading(&w, failed, compute);
    report(&mut w, 0, vec![sample]);
    report(&mut w, 0, vec![sample]);
    w.report(0, failed, NodeEnd::Ended, 1, 0);
    assert!(
        w.core
            .state()
            .gpu_profiles
            .prediction(&w.job(failed).spec, Time(w.now))
            .is_none()
    );
    train(&mut w, "work", compute);
    let mut spec = task("work", 4);
    spec.cred = cred(USER);
    let history = &w.core.state().gpu_profiles;
    assert_eq!(history.prediction(&spec, Time(w.now)), Some(compute));
    assert_eq!(
        history.prediction(&spec, Time(w.now) + Span::from_secs(7 * 86400)),
        None
    );
    spec.script = Some(crate::ids::BlobId([4; 16]));
    assert_eq!(history.prediction(&spec, Time(w.now)), None);
}

/// Independent service model. A unit of work lasts 1,000 ms in isolation.
/// Pairs drain at most 100 units of each engine per tick. The slowest engine
/// decides completion time. Tensor work already contributes to compute.
fn service(a: Load, b: Load) -> (u32, u32) {
    let engines = |p: Load| {
        [
            p.compute,
            p.memory.unwrap(),
            p.pcie.unwrap(),
            p.nvlink.unwrap(),
        ]
    };
    let totals = engines(a)
        .into_iter()
        .zip(engines(b))
        .map(|(x, y)| u32::from(x) + u32::from(y));
    let elapsed = totals.clone().max().unwrap().max(100) * 10;
    (elapsed, totals.sum::<u32>() * 10)
}

#[test]
fn matched_two_card_workloads_compare_utilization_and_tail_latency() {
    let run = |enabled| {
        let mut times = Vec::new();
        let mut work = 0;
        for peak in [80, 85, 90, 95] {
            for a in 0..4 {
                for b in a + 1..4 {
                    let demands = [pressure(a, peak), pressure(b, peak)];
                    for order in [[0, 1], [1, 0]] {
                        let mut w = site(1, 2, enabled);
                        let names = ["first", "second"];
                        for i in 0..2 {
                            train(&mut w, names[i], demands[i]);
                        }
                        let owners = hosts(&mut w, demands[0], demands[1]);
                        for i in order {
                            let id = w.submit(task(names[i], 4));
                            let other = usize::from(location(&w, id) == location(&w, owners[1]));
                            let (ms, useful) = service(demands[i], demands[other]);
                            times.push(ms);
                            work += useful;
                        }
                    }
                }
            }
        }
        times.sort_unstable();
        let p95 = times[(95 * times.len()).div_ceil(100) - 1];
        let utilization = 100.0 * f64::from(work) / (4.0 * f64::from(times.iter().sum::<u32>()));
        println!(
            "pairing={enabled} pairs={} simulated engine utilization={utilization:.3}% p95={p95} ms",
            times.len()
        );
        (utilization, p95)
    };
    let (baseline, slow) = run(false);
    let (paired, fast) = run(true);
    assert!(
        paired > baseline && fast < slow,
        "the matched workload should benefit"
    );
}
