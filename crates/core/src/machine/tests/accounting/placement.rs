//! Limits and licences are independent conditions on the same start.

use super::*;
use crate::spec::Constraint;

fn tool(cpus: u32) -> JobSpec {
    let mut spec = batch(cpus);
    spec.res.set_extras(|e| e.licenses = Some("solver".into()));
    spec
}

fn site() -> World {
    let mut cfg = config(1);
    cfg.params.licenses = vec![("solver".into(), 1)];
    let mut spare = PartitionConfig::simple("spare", vec!["n0".into()]);
    spare.sharing.spare = true;
    cfg.partitions.push(spare);
    World::accounted_by(cfg)
}

fn explanation(w: &World, job: JobId) -> crate::sched::Explanation {
    let waiting = w.job(job);
    let state = w.core.state();
    let mut result = w.core.scheduler().explain(
        job,
        &waiting.spec.res,
        waiting.limit,
        false,
        (&|name| state.gres(name), &|name| state.node(name)),
        Time(w.now),
    );
    result.remove(0)
}

#[test]
fn a_limit_never_reserves_a_licence_and_a_licence_never_bypasses_a_limit() {
    let mut w = site();
    w.modify(Entity::User, "alice", jobs_at_once(Some(1)));
    let first = w.submit_of(ALICE, batch(1));
    let waits = w.submit_of(ALICE, tool(2));
    assert_eq!(w.why(waits), "AssocMaxJobsLimit");
    let second = w.submit_of(BOB, tool(2));
    assert_eq!(w.state(second).0, JobState::Running);
    w.restart();
    assert_eq!(w.why(waits), "AssocMaxJobsLimit");
    w.done(first);
    assert_eq!(w.state(waits), (JobState::Pending, Reason::Licenses));
    let told = explanation(&w, waits);
    assert_eq!(told.licenses[0].name, "solver");
    assert_eq!(told.licenses[0].free, 0);
    assert_eq!(told.start.as_ref().map(|t| t.0), Some(Time(600_000)));
    assert_eq!(told.after, [second]);
    w.done(second);
    let alloc = w.job(waits).alloc.as_ref().expect("starts now");
    assert_eq!(alloc.licenses, [("solver".into(), 1)]);
    assert_eq!(alloc.billing, 2);
    assert_eq!(alloc.assoc, w.job(waits).spec.assoc);
}

#[test]
fn per_gpu_cpu_floor_counts_in_placement_memory_and_the_ledger() {
    let mut cfg = config(2);
    cfg.gres_types = vec!["gpu".into()];
    for node in &mut cfg.nodes {
        node.devices = vec![
            DeviceConfig {
                kind: "gpu".into(),
                model: None,
                file: None,
                units: 1,
                shared_as: None
            };
            2
        ];
    }
    let mut w = World::accounted_by(cfg);
    let mut spec = batch(1);
    spec.res = Resources {
        min_nodes: 2,
        max_nodes: Some(2),
        ntasks: Some(12),
        ntasks_per_node: Some(6),
        mem: Some(MemReq::PerCpu(100)),
        gres: vec![GresReq {
            kind: "gpu".into(),
            model: None,
            count: 2,
            per: Per::Node,
        }],
        ..Resources::default()
    };
    spec.res.set_extras(|e| e.cpus_per_gpu = Some(5));
    w.modify(
        Entity::Account,
        "sci",
        of_the_group(Amount::GrpTres, "cpu", 19),
    );
    let job = w.submit_of(ALICE, spec.clone());
    assert_eq!(w.why(job), "AssocGrpCpuLimit");
    w.modify(
        Entity::Account,
        "sci",
        of_the_group(Amount::GrpTres, "cpu", 20),
    );
    let alloc = w
        .job(job)
        .alloc
        .as_ref()
        .expect("twenty processors are enough");
    assert_eq!((alloc.cpus(), alloc.tasks(), alloc.billing), (20, 12, 20));
    for node in &alloc.nodes {
        assert_eq!(
            (node.cpus, node.tasks, node.mem_mb, node.devices.len()),
            (10, 6, 1000, 2)
        );
    }
    spec.res.set_extras(|e| e.cpus_per_gpu = Some(17));
    let reply = w.ask_as(1, named(BOB), Request::Submit(Box::new(spec)));
    assert_eq!(failed(&reply), Some(ErrorCode::NodeConfig));
}

#[test]
fn a_guest_cannot_take_a_licence_that_the_owner_holds() {
    let mut w = site();
    let first = w.submit_of(ALICE, tool(2));
    let guest = JobSpec {
        partitions: vec!["spare".into()],
        ..tool(1)
    };
    let second = w.submit_of(BOB, guest);
    let told = explanation(&w, second);
    assert!(told.guest);
    assert_eq!(told.start, None);
    assert_eq!(told.licenses[0].free, 0);
    w.done(first);
    assert!(w.job(second).alloc.as_ref().expect("starts").guest);
}

#[test]
fn a_rejected_allocation_leaves_the_licence_for_somebody_else() {
    for part in ["main", "spare"] {
        let mut w = site();
        w.modify(
            Entity::User,
            "alice",
            of_the_group(Amount::MaxTresPj, "cpu", 2),
        );
        let mut whole = tool(1);
        whole.partitions = vec![part.into()];
        // The request itself fits, the allocation of a whole node does not.
        whole.res.exclusive = true;
        let too_much = w.submit_of(ALICE, whole);
        assert_eq!(w.state(too_much).0, JobState::Pending);
        let told = explanation(&w, too_much);
        assert_eq!(told.start, None);
        assert_eq!(told.blocked, Some(w.job(too_much).reason));
        assert_eq!(told.limit.unwrap().asked, 32);
        let runs = w.submit_of(BOB, tool(2));
        assert_eq!(w.state(runs).0, JobState::Running);
    }
}

#[test]
fn a_preference_over_the_limit_can_fall_back_to_a_smaller_allocation() {
    let mut cfg = config(2);
    for node in &mut cfg.nodes {
        node.features.push("fast".into());
    }
    let mut w = World::accounted_by(cfg);
    w.modify(
        Entity::User,
        "alice",
        of_the_group(Amount::MaxTresPj, "cpu", 2),
    );
    let both = Constraint::Count(Box::new(Constraint::Has("fast".into())), 2);
    let mut needed = batch(1);
    needed.res.constraint = Some(both.clone());
    let waits = w.submit_of(ALICE, needed);
    assert_eq!(w.state(waits).0, JobState::Pending);
    let mut wanted = batch(1);
    wanted.res.set_extras(|e| e.prefer = Some(both));
    let fits = w.submit_of(ALICE, wanted);
    assert_eq!(w.state(fits).0, JobState::Running);
    assert_eq!(w.job(fits).alloc.as_ref().unwrap().nodes.len(), 1);
}

#[test]
fn an_owner_uses_cores_of_the_guest_that_was_told_to_leave() {
    let mut w = site();
    let guest = JobSpec {
        partitions: vec!["spare".into()],
        ..batch(12)
    };
    let stays = w.submit_of(BOB, guest.clone());
    let leaves = w.submit_of(BOB, guest);
    let owner = w.submit_of(ALICE, tool(16));
    assert_eq!(w.state(stays).0, JobState::Running);
    assert_eq!(w.state(leaves).0, JobState::Preempted);
    let arriving = w.core.scheduler().arrival(owner).expect("has a place");
    let kept = &w.job(stays).alloc.as_ref().unwrap().nodes[0];
    assert!(!arriving.alloc.nodes[0].cores.intersects(&kept.cores));
    w.report(0, leaves, NodeEnd::Yielded, 0, 15);
    assert_eq!(w.state(owner).0, JobState::Running);
}

#[test]
fn a_job_over_its_limit_cannot_drive_out_a_guest() {
    let mut w = site();
    w.modify(
        Entity::User,
        "alice",
        of_the_group(Amount::MaxTresPj, "cpu", 2),
    );
    let guest = JobSpec {
        partitions: vec!["spare".into()],
        ..batch(32)
    };
    let guest = w.submit_of(BOB, guest);
    let mut whole = tool(1);
    whole.res.exclusive = true;
    let waits = w.submit_of(ALICE, whole);
    assert_eq!(w.state(waits).0, JobState::Pending);
    assert_eq!(w.state(guest).0, JobState::Running);
}

#[test]
fn specialization_limits_and_final_debits_distinguish_cores_from_threads() {
    use crate::specialization::Request as Spec;
    for (requested, billed, usable) in [(Spec::Cores(2), 28, 28), (Spec::Threads(3), 32, 29)] {
        let mut cfg = config(1);
        cfg.params.allow_spec_resources_usage = true;
        cfg.params.node.constrain_cores = true;
        let mut w = World::accounted_by(cfg);
        w.hardware.enforcement.cores = true;
        w.hardware.socket_topology = true;
        w.hello(0, &[], Vec::new());
        w.modify(
            Entity::Account,
            "sci",
            of_the_group(Amount::GrpTres, "cpu", billed - 1),
        );
        let mut spec = batch(1);
        spec.res.exclusive = true;
        spec.res.set_extras(|e| e.specialization = Some(requested));
        let id = w.submit_of(ALICE, spec);
        assert_eq!(w.why(id), "AssocGrpCpuLimit");
        w.modify(
            Entity::Account,
            "sci",
            of_the_group(Amount::GrpTres, "cpu", billed),
        );
        let alloc = w.job(id).alloc.as_ref().unwrap();
        assert_eq!(alloc.billing, billed);
        assert_eq!(alloc.nodes[0].usable_cpus(), usable);
        w.wait(7);
        w.done(id);
        assert_eq!(
            w.used("alice"),
            (u128::from(billed) * 7, u128::from(billed) * 7)
        );
    }
}
