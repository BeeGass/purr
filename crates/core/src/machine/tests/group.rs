//! Atomic heterogeneous submission and scheduling against the live state machine.

use super::*;

fn group(w: &mut World, specs: Vec<JobSpec>) -> [JobId; 2] {
    let Reply::Submitted { job, .. } = w.ask(USER, Request::Group(specs)) else {
        panic!("expected a group")
    };
    [job, JobId(job.0 + 1)]
}

#[test]
fn a_same_name_singleton_cannot_wait_on_its_own_group() {
    let mut w = World::new();
    let mut later = batch(1);
    later.dependency = Some(Dependency {
        all: true,
        terms: vec![DepTerm::Singleton],
    });
    let refused = w.ask(USER, Request::Group(vec![batch(1), later]));
    assert!(matches!(refused, Reply::Refused(_)));
    assert_eq!(w.core.state().next_job, 1);
}

#[test]
fn a_failure_late_in_admission_leaves_no_id_job_or_charge() {
    let mut cfg = config(1);
    cfg.params.max_jobs = 1;
    let mut w = World::with(cfg);
    let before = w.core.state().applied;
    let denied = w.ask(USER, Request::Group(vec![batch(1), batch(2)]));
    assert!(matches!(denied, Reply::Refused(_)));
    assert_eq!(w.core.state().applied, before);
    assert_eq!(w.core.state().next_job, 1);
    assert_eq!(w.submit(batch(1)), JobId(1));
}

#[test]
fn groups_release_all_or_nothing_across_hold_recovery_and_deadline() {
    let mut w = World::new();
    let held = JobSpec {
        hold: true,
        ..batch(6)
    };
    let [first, second] = group(&mut w, vec![batch(24), held]);
    assert_eq!(w.launches(), []);
    w.restart();
    assert_eq!(w.state(first).0, JobState::Pending);
    assert_eq!(w.ask(USER, Request::Release(sel(second))), OK);
    assert_eq!(w.state(first).0, JobState::Running);
    assert_eq!(w.state(second).0, JobState::Running);
    assert_eq!(w.job(first).start, w.job(second).start);
    w.done(first);
    w.done(second);
    let limited = JobSpec {
        deadline: Some(Time::from_secs(601)),
        ..batch(16)
    };
    let [a, b] = group(&mut w, vec![batch(32), limited]);
    w.wait(2);
    assert_eq!(w.state(b).0, JobState::Deadline);
    assert_eq!(w.state(a).0, JobState::Cancelled);
}

#[test]
fn a_waiting_group_reserves_neither_cores_nor_licences() {
    let mut cfg = config(1);
    cfg.params.licenses = vec![("tool".into(), 1)];
    let mut w = World::with(cfg);
    let mut small = batch(2);
    small.res.set_extras(|e| e.licenses = Some("tool".into()));
    let [a, b] = group(&mut w, vec![small.clone(), small.clone()]);
    assert_eq!(w.state(a).0, JobState::Pending);
    assert_eq!(w.state(b).0, JobState::Pending);
    let other = w.submit(small);
    assert_eq!(w.state(other).0, JobState::Running);
    w.restart();
    assert_eq!(w.ask(USER, cancel(b)), OK);
    assert_eq!(w.state(a).0, JobState::Cancelled);
    assert_eq!(w.state(b).0, JobState::Cancelled);
    assert_eq!(w.state(other).0, JobState::Running);
}

#[test]
fn a_cpu_component_leaves_the_only_gpu_node_for_its_peer() {
    let mut cfg = config(2);
    cfg.gres_types = vec!["gpu".into()];
    cfg.nodes[0].devices = vec![DeviceConfig {
        kind: "gpu".into(),
        model: None,
        file: None,
        units: 1,
        shared_as: None,
    }];
    let mut w = World::with(cfg);
    let mut gpu = batch(32);
    gpu.res.gres = vec![GresReq {
        kind: "gpu".into(),
        model: None,
        count: 1,
        per: Per::Node,
    }];
    let [loader, training] = group(&mut w, vec![batch(32), gpu]);
    assert_eq!(
        w.job(loader).alloc.as_ref().unwrap().nodes[0].node,
        NodeIdx(1)
    );
    assert_eq!(
        w.job(training).alloc.as_ref().unwrap().nodes[0].node,
        NodeIdx(0)
    );
    assert_eq!(w.job(loader).start, w.job(training).start);
}

#[test]
fn a_failed_joint_trial_cannot_evict_a_guest() {
    let mut cfg = config(1);
    let mut spare = PartitionConfig::simple("spare", vec!["n0".into()]);
    spare.sharing.spare = true;
    cfg.partitions.push(spare);
    let mut w = World::with(cfg);
    let guest = w.submit(JobSpec {
        partitions: vec!["spare".into()],
        ..batch(32)
    });
    let [first, _] = group(&mut w, vec![batch(32), batch(2)]);
    assert_eq!(w.state(guest).0, JobState::Running);
    w.ask(USER, cancel(first));
    let [a, b] = group(&mut w, vec![batch(20), batch(12)]);
    assert_eq!(w.state(guest).0, JobState::Preempted);
    assert_eq!(w.state(a).0, JobState::Pending);
    assert_eq!(w.state(b).0, JobState::Pending);
    w.report(0, guest, NodeEnd::Yielded, 0, 15);
    assert_eq!(w.state(a).0, JobState::Running);
    assert_eq!(w.state(b).0, JobState::Running);
}
